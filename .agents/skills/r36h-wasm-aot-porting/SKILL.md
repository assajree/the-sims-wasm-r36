---
name: r36h-wasm-aot-porting
description: >-
  Build, cross-compile, and deploy Rust x86-to-WASM projects as native ARM64 AOT
  binaries for R36H/R36S (RK3326, 1 GB RAM, playOS Kernel 4.4.189) using Docker
  (`rust:*-slim`) and Wasmtime 51. Use when compiling Rust in Docker, matching
  Wasmtime AOT runtime-only features without Cranelift, configuring zero-sysroot
  SDL2/GLES2 KMSDRM + ALSA launchers, sharing linear memory across guest threads,
  adding zero-sysroot pure-Rust Win32 GDI Thai/Unicode text rendering (CP874 +
  DrawTextA), running read-only Docker headless tests, or smoke-testing builds on
  R36H over SSH.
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
- Base ARM64 cross-compile Docker images on Debian 12 Bookworm (`rust:1.88-slim`, glibc 2.36 <= playOS Debian 13 Trixie glibc 2.41) with `gcc-aarch64-linux-gnu` + `libc6-dev-arm64-cross` + `binutils-aarch64-linux-gnu`.

## 2. Large Game WASM -> ARM64 AOT (Wasmtime 51 Feature Parity)
- **Avoid `wasm2c`** on statically translated PC game binaries (`>10 MiB` / `>10k` functions): it explodes into `>675 MiB` of C source.
- **Cross-compile via Wasmtime AOT**:
  1. Validate: `wasm-validate guest.wasm`.
  2. Compile: `wasmtime compile --target aarch64-unknown-linux-gnu -O opt-level=2 guest.wasm -o guest.aarch64.cwasm` (or in-process via `Config::cranelift_opt_level(OptLevel::Speed)` + `generate_address_map(false)` to shed ~23.5 MiB of `.wasmtime.addrmap`, e.g. `137 MiB -> 113.5 MiB`). **Never use `OptLevel::SpeedAndSize` (`-Os`)** — empirical benchmarks show translated x86→WASM runs **~1.5× slower** under `-Os`.
  3. Verify ARMv8.0-A Cortex-A35 safety via `readelf -x .wasmtime.engine guest.aarch64.cwasm` (`has_lse=0`, `use_bti=0`, `has_pauth=0`).
  4. **Critical `Cargo.toml` feature parity (no Cranelift!)**: Default `wasmtime 51 compile` CLI embeds GC (`gc-copying`), `threads`, `component-model-async` (`concurrency_support`), and `stack-switching` in `.wasmtime.engine`. Using only `["runtime", "std"]` fails `Module::deserialize_file`. Pin the exact major version with all runtime-side features while excluding `cranelift` (and add `wasmtime/all-arch` to the host-only `jit` feature so the host binary can cross-AOT `aarch64-unknown-linux-gnu` directly):
     ```toml
     [features]
     default = []
     jit = ["wasmtime/cranelift", "wasmtime/all-arch"]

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

## 6. R36H 2-Stage Deployment & Non-Interactive SSH
- **2-stage deploy**: Push only the native binary + `.cwasm` + compact metadata + PE executables first and run a 5s headless smoke test on R36H (`Module::deserialize_file` + entry) *before* transferring multi-GB game data. For 10,000+ small files, prefer SD card reader or uncompressed `tar` over raw LAN TCP instead of `rsync` over SSH.
- **Check running process before deploy**: Before `scp`-ing binaries or `.cwasm` to R36H, check whether the target executable is still running using **`pidof <binary_basename>`** (e.g. `pidof sims-r36h.aarch64`). **Never** use `pgrep -f <bin>` (matches the SSH `bash -c` command line itself) or `pgrep -x` on binary names `> 15` chars (Linux `/proc/<pid>/comm` truncates at 15 chars and silently returns 0 matches). If running, ask the user to exit the game first instead of overwriting files in-flight.
- **Without `sshpass`**: Use a temporary `0700` `SSH_ASKPASS` script with `SSH_ASKPASS_REQUIRE=force` and **`setsid -w`** (`-w` is mandatory so `setsid` waits for exit and captures stdout).
- **Fail-fast multi-step SSH/SCP scripts**: Always start multi-step deploy commands (`ssh` pre-check/backup -> `scp` -> `ssh` verify) with `set -euo pipefail` in the outer shell so transient Wi-Fi drops (`No route to host`) abort immediately instead of skipping backup/config steps.

## 7. Hardware-Composited Win32 `.cur` Overlay on KMSDRM
- **Root cause**: Win32 DirectDraw games (e.g., *The Sims 1*) rely on OS cursors (`LoadCursorFromFileA` -> `SetCursor` -> `ShowCursor`) and never draw the cursor into the framebuffer, leaving it invisible under KMSDRM (`SDL_ShowCursor(0)`).
- **Zero-upstream interception**: Intercept `user32.dll!LoadCursorFromFileA` in the native host dispatcher to decode `.cur` sprites (`1bpp` XOR+AND / `4/8/32bpp`) and return unique `HCURSOR` handles, while tracking `SetCursor` and `ShowCursor` (`visible && ever_set && active != 0`) so loading screens stay cursor-free and Neighborhood/gameplay cursors appear automatically.
- **60 FPS Screen-Pixel 1:1 GLES2 overlay**:
  - Skip redundant `glTexSubImage2D` uploads when `frame.seq == last_uploaded_seq` and use non-blocking `try_take_frame()` in the VSync loop so analog cursor movement stays at 60 FPS even when the guest renders at 5–7 FPS.
  - Render the cursor at **Screen-Pixel 1:1** (`sprite_px * scale` snapped with `.round()` on the `640×480` screen, `GL_NEAREST`, alpha-blended via `GL_SRC_ALPHA / GL_ONE_MINUS_SRC_ALPHA`, mapped through `uv_rect`) so edges stay razor-sharp in both `0.8×` fit and `1:1` zoom modes.

## 8. Boot Profiling, Read-Only `mmap` I/O & Warm-Start Snapshots (x86_64 <-> ARM64)
- **Profile before tuning**: Sample `env.blockTrace(guest_va)` + per-API exec/wait + `FdPool` I/O counts (`--profile-boot`) to isolate real bottlenecks.
- **Avoid read amplification on `.far`/`.iff` random seeks**: Do NOT use large user-space read-ahead blocks (e.g. `128 KiB`) for tiny ~222 B random archive header reads. Use read-only `libc::mmap(PROT_READ, MAP_PRIVATE)` (`MMAP_POOL_CAPACITY = 96..128`) + stack-buffered zero-copy `ReadFile` (`<= 4 KiB`) + persistent VFS index cache (`vfs_index_v1.json`) + `BTreeMap::range` for `FindFirstFileA`.
- **Zero-allocation Win32 dispatch**: Use stack `[u32; 16]` args, borrow `&Binding`, lazy-sync `SharedGuestMemory` via `committed_bytes()`, inline `Interlocked*`, and skip full `service_host_locked` on uncontended `LeaveCriticalSection`.
- **Architecture-independent Warm-Start Snapshot**:
  - Guest 32-bit RAM, 16 Wasm register globals, `fpuControl`, and `sims_runtime::{Process, Kernel}` are identical across x86_64 and ARM64.
  - Resume mid-function without Wasm stack serialization via `RESUME_NEXT` + compact `sims_guest.blocks.bin` (`blocksByFunc`) + `runAt` loop; store coalesced non-zero 4 KiB RAM runs for direct sequential restore (~4.5s total boot on R36H vs ~235s cold boot).
  - Re-link `Display`, `Events`, `Registry`, `Files` lazy readers, and `CursorState` handles on restore; carry `mono_offset_ms` so Win32/audio clocks stay monotonic.
  - **In-game Exit `options.iff` trap**: `Sims.exe` appends ~3.6 KiB `UserData/options.iff` to `save_journal.sms1` on exit. Validate journal compatibility via append-only prefix CRC32 (tolerating `<= 8–16 KiB` tails) and auto-refresh the snapshot ~2.5s after real house saves at a clean `PeekMessageA` boundary.
  - **`bincode` positional compatibility trap**: `bincode` does **not** support `#[serde(default)]` for newly added fields — adding a serialized field to `Surface`/`Graphics`/`Kernel` breaks existing `warmboot_v1.snap` files (`Found an Option discriminant that wasn't 0 or 1`) and forces a ~3–4 min cold boot. Mark runtime-only flags `#[serde(skip)]` (or `#[serde(skip, default = "...")]`) and flush any deferred state before saving a snapshot.
  - **Stale snapshot when `func_count` is unchanged**: Checking only `version`, `lang`, `entry`, `func_count`, and journal CRC does not detect compiler/kernel codegen changes that preserve function count — always delete `saves/warmboot_v1.snap` after rebuilding `.cwasm` (or store a `blocks.bin`/`.cwasm` hash in `SnapshotHeader`).

## 9. Copyright-Safe GitHub Releases, Cross-Platform `sims-builder` & `playfe` Packaging
- **Legal asset split**: Distribute only open-source port files (`sims-r36h-<tag>.zip`: `sims.sh`, `images/sims-thumb.png`, `sims/sims-r36h.aarch64`, `sims/sims.cfg`) and standalone PC compiler binaries (`sims-builder-win-x86_64.exe`, `sims-builder-linux-x86_64`) + `SHA256SUMS.txt`. **Never** distribute `.wasm`/`.cwasm` compiled from EA binaries.
- **Native Windows `.exe` without Unix leaks**: Keeping `crates/native-host` without `src/lib.rs` lets `cargo build --release --features jit --bin compile_guest` build natively on `windows-latest` MSVC without compiling Linux-only `mmap`/`dlopen` code in `src/main.rs`. Support Windows folder drag-and-drop (`cfg!(windows) && args.len() == 2`).
- **GitHub Actions CI (`.github/workflows/release.yml`)**: Build `sims-r36h.aarch64` on `ubuntu-22.04` (glibc 2.35 <= playOS 2.41) with an automated `0` Cranelift symbol check, and always escape backticks (`` \`...\` ``) inside unquoted `cat <<EOF` release-notes heredocs.
- **No on-device AOT & `.cwasm` reuse**: Never run Cranelift AOT on 1 GB RAM RK3326 devices (1.2–2.0 GB peak -> OOM). Installs with identical `Sims.exe`/`gimex.dll`/`ijl10.dll` SHA256 (e.g. *Complete Collection* vs *8 in 1*) share the exact same `.cwasm`/`.meta.json`/`.blocks.bin`; just delete `saves/warmboot_v1.snap` and `saves/vfs_index_v1.json` when swapping `gamedata/`.
- **`playfe` `<Stem>` matching**: Keep `<Stem>.sh`, `images/<Stem>-thumb.png`, and `<Stem>/` case-sensitively aligned (`sims.sh`, `images/sims-thumb.png`, `sims/`).

## 10. Zero-Sysroot Pure-Rust Win32 GDI Thai Localization (`CP874` + `DrawTextA`) & Docker `:ro` Testing
- **Codepage & Locale (`0x41e` / `CP874`)**: Keep `ansi_codepage` (default `1252`, Thai `874`) and `lcid` (default `0x409`, Thai `0x41e`) in `Kernel` and expose `set_locale(lcid, acp)`. Support `874` in `MultiByteToWideChar` / `WideCharToMultiByte` / `GetACP` / `GetOEMCP` / `IsValidCodePage` / `GetCPInfo`, and allow `0x41e` + `U+0E01..U+0E5B` in `GetStringTypeA/W`, `LCMapStringW`, and `GetLocaleInfoA/W`.
- **Win32 GDI Multi-Slot `SelectObject` & `DIBSection` Blit**: Separate DC selection slots by object kind (`selected_bitmap`, `selected_font`, `selected_brush`, `selected_pen`) so `SelectObject(hdc, hfont)` never clobbers the active `HBITMAP`. Store `top_down = (biHeight < 0)`, `BI_BITFIELDS` masks, and palette entries in `Bitmap`, and blit glyph alpha coverage row-by-row for `1/4/8/16/24/32bpp` DIBs.
- **Pluggable Pure-Rust Shaper/Rasterizer (Zero C Sysroot)**: Expose a `#[serde(skip)]` `TextRenderer` trait from the upstream runtime crate (zero new upstream Cargo deps; fallback to legacy measurement in unit tests; preserve across `restore_snapshot()` and bump `SNAP_VERSION` on struct changes). Implement it in the native host with `rustybuzz` (OpenType GSUB/GPOS Thai mark positioning) + `ab_glyph_rasterizer` + `NotoLoopedThai-{Regular,Bold}.ttf`, cluster-safe `DT_WORDBREAK`, and tunable `--font-size-boost` for 3.5" `640×480` screens (`NEEDED` stays `[libgcc_s.so.1, libm.so.6, libc.so.6]`).
- **Read-Only Docker Headless Game Verification**: When game assets live outside the workspace (e.g. `/mnt/d/Game/...`), run x86_64 headless PNG verification inside Docker with `-v "/mnt/d/Game/The Sims:/gamedata:ro" -v /usr/share/fonts/truetype/noto:/fonts:ro` to guarantee strict read-only asset safety without requiring host sandbox bypasses.
- **Thai-Subset Font Coverage Trap (`NotoLoopedThai`)**: System `NotoLoopedThai-{Regular,Bold}.ttf` fonts are Thai-only subsets (contain Thai glyphs + `.` `•` `-` `*`, but **no** ASCII Latin `A–Z`/`a–z`). Mixing English words like `"Start"` into a `ThaiTextRenderer` string renders `.notdef` tofu boxes — keep Thai UI/splash strings 100% Thai (e.g., `"กดปุ่ม สตาร์ท เพื่อข้าม"`) or verify the TTF `cmap` before mixing scripts.

## 11. OS-Aware Gamepad Mapping, GPU FPS OSD & Companion Config TUI
- **OS-Aware A/B Mouse Mapping (`GO-Super Gamepad`: `b0`=B, `b1`=A)**: Mirror `playfe`'s OK/Cancel convention in native SDL2 hosts (`playfe.cfg` `swap_ab=true` -> A=Left Click, `false`/unset -> B=Left Click; fallback to `/var/cache/Switch_AB` / `es_settings.cfg` `InvertButtons`), with a `--swap-ab auto|a|b` config override.
- **Combo-Guarded Center Buttons**: Trigger `Select`/`Start` single-button actions on key *release* only when not consumed by `Select+Start` clean quit.
- **Continuous `WM_KEYDOWN` Auto-Repeat for Analog Camera Pan**: Legacy Win32 games (e.g., *The Sims 1*) step arrow-key camera panning on `WM_KEYDOWN` repeats rather than `GetAsyncKeyState` alone. While a Right Stick pan direction is held, emit `InputEvent::Key { down: true, repeat: true }` periodically (e.g., every `50 ms` / 20 Hz) so panning continues smoothly without repeated stick flicks.
- **Timed Multi-Frame Key Hold & Unconditional `F1` Mode-Reset**: Never emit `WM_KEYDOWN` and `WM_KEYUP` in the same frame (`0 ms` apart) for gamepad-mapped hotkeys — legacy Win32 `GetAsyncKeyState`/`PeekMessageA` drops same-frame taps (`VK_SPACE`, `F1`+speed). Use a timed deferred key queue (`~80 ms` hold, `~140 ms` gap between sequenced keys like `F1` -> speed), and prefix `Start`/`PlayPause` with `VK_F1` unconditionally so mouse-opened panels (`F4`/`F5`) always return cleanly to Live Mode.
- **Zero-Overhead GPU FPS OSD**: Render a tiny 5×7 RGBA badge texture only when the formatted FPS string changes (e.g. every `500 ms`) and alpha-blend on GLES2 (`GL_NEAREST`, `GL_SRC_ALPHA / GL_ONE_MINUS_SRC_ALPHA`).
- **Companion `<Stem>_Config.sh` TUI**: Pair the port with a pure-ASCII `dialog --menu` + `gptokeyb` configurator (`controls.cfg` + `*.cfg` + snapshot reset) and matching `512×512` `images/<Stem>_Config-thumb.png` for `playfe`.

## 12. RK3326 ARM64 AOT & Graphics Performance Tuning
- **Compiler-level native AOT mode (opt-in to preserve upstream tests)**: Add an opt-in native mode (e.g. `Compiler::with_native_kernels(true)`) that:
  1. Promotes CPU-register globals into Wasm locals across guest memory `load`/`store`s and publishes only at control/call barriers (`uses >= 2`).
  2. Emits cooperative `block_checkpoint` polls **only at function entry and loop headers** (backward branch targets) with a relaxed interval (e.g. `32768`) and omits per-block `TRAP_VA` writes — shrinking ARM64 `.cwasm` by ~19% and RSS by ~28 MiB for Cortex-A35's 32 KiB L1I cache.
  3. Prefer **whole-function** `env.nativeKernel` replacements (`Op::CALL` + `Op::RETURN`) over per-span inner-loop hooks when surrounding classify/copy/tail loops still dominate profiles (e.g., `0x498830` dropped from `25.29%` -> `0.00%` using ARM64 NEON 16-pixel `vmaxvq_u8` transparent-skip and `vminvq_u8` + `vst1q_u8`×2 opaque copy). Keep very short loops (8–15 byte string hashes) inline in register-promoted Wasm.
- **Opt-in runtime optimizations (preserve upstream white-box tests)**: When deferring work inside an upstream runtime crate (e.g., lazy `Surface_Unlock` readback via `host_pixels_current` — `11,363 ms -> 98 ms`), gate it behind an opt-in flag (`default = false`, enabled in `native-host/src/main.rs`) so upstream white-box unit tests inspecting internal fields stay 100% green, and always flush deferred buffers before saving snapshots.
- **Profile active gameplay, not frame-capped menus**: Idle menus/neighborhoods may be self-capped by the game (~5 FPS); expose a config toggle (e.g. `SIMS_PROFILE="1"` -> `--profile-boot`) to capture real in-lot / camera-pan profiles.
- **Runtime D3D/DDraw fast-paths & DirectDraw lock contract**: Use `f32` incremental edge stepping, const RGB565/555/4444 LUTs, pure-integer texture combine, zero-alloc frustum fast-path, per-draw `view_proj`/`normal` precomputation, ARM64 NEON 8-pixel color-key blit (`vld1q_u8`/`vceqq_u16`/`vbslq_u16`/`vst1q_u8`), lock-free inline Win32 Rect fast-paths, and `DDLOCK_READONLY` zero-copy unlock. **Never** restrict `Surface_Unlock` copy to sub-rect rows when `Surface_Lock` returns the full-surface base pointer (callers may write outside the locked sub-rect).
- **Zero-Copy Guest-RAM Blit/D3D & Zero-Alloc Span Rasterizer**: When `lazy_unlock == true`, expose optional `GuestMemory::{slice,slice_mut,slices_mut_pair}` (default `None` to preserve upstream/browser/tests) so `Surface_Blt` and D3D color+depth targets operate directly in `guest_pixels` (eliminating `960 KiB` `Surface_Lock` <-> `Surface_Blt`/`D3D` ping-pong: `Surface_Lock` `0.240 -> 0.0061 ms/call`, `39.5x` faster; always check non-overlap and fall back on self-blit or `tex == target`). Reuse D3D vertex/index/light/point buffers via `#[serde(skip)] DrawScratch` (bincode-safe), skip 1 KiB palette copies for non-8bpp surfaces, skip software `f32` depth writes/clears when native 16-bit depth is attached, and use analytic per-row x-span bracketing + incremental `f32` stepping + constant-`rhw` affine fast-path + exact division-free `div255`.
- **Mid-Function Block-Jump Native Kernels & Inline Wasm Leaf Kernels**:
  - When a hot guest function contains virtual `Lock`/`Unlock` or setup calls at its prologue/epilogue (preventing whole-function replacement, e.g., RLE8 blitter `0x606395` or 1bpp bitmap font `0x60a98a`), hook the pure-loop entry basic block via `env.nativeKernel` and jump straight to the post-loop block (`NEXT = successor`, `BR depth + 1`) without per-iteration budget drain.
  - For tiny leaf functions called millions of times (e.g., `0x5b8dba` string hash), prefer a **whole-function inline Wasm** local loop (`Op::I32_LOAD8_S` -> ARM64 `ldrsb`, zero stack push/pop, zero host boundary crossing, zero per-byte `CHECKPOINT_BUDGET_GLOBAL` drain) over a per-span kernel that skews `blockTrace` samples (`17.74% -> 0.00%`).
- **Uncontended `CriticalSection` Fast-Path (Bincode-Safe)**: In a cooperative `TurnScheduler`, 99.99% of `EnterCriticalSection`/`LeaveCriticalSection` calls are uncontended. Expose `try_enter_critical_section_fast`/`try_leave_critical_section_fast` on `Kernel` (zero struct changes) and dispatch them inline alongside `Interlocked*` to bypass `clock_gettime`, `advance_time`, and `finish_call` (`1.22M -> 106` contended calls).
- **Focused Scene Profiling & Background `SleepEx` Accounting**: Long mixed-gameplay profiles hide scene-specific bottlenecks (e.g., furnished-house camera panning); capture focused 20–30s profiles performing only the target action. In cooperative-turn profilers, remember that `exec` time reported on background-thread `SleepEx` (`tid > 1`) includes wall time waiting for `acquire_turn` while `tid=1` runs guest code, not actual `SleepEx` CPU cost.
- **Mid-Function Kernel `build_segments` Fallthrough Trap**: When hooking a mid-function basic block with `env.nativeKernel`, straight-line fallthrough merging in `build_segments()` can inline the target block into its predecessor and jump straight to its branch targets (bypassing the hook with `ok=0`). Always verify mid-function hooks with `aarch64-linux-gnu-objdump --disassemble=<func> *.cwasm` plus `ok`/`fallback` diagnostic counters in `--profile-boot`, and hook all post-branch entry blocks (e.g., `0x6064b8 | 0x6064c2 | 0x606649`) when fallthrough merging occurs.
- **Native Rust MP3 Offload (`symphonia 0.6.1`) & Bit-Reservoir Reset Invariant**: Offload guest software MP3 decoders (`LBMPEG`, `~30–35%` Guest CPU) via a per-instance `symphonia` `AudioDecoder` pool (`well_known::CODEC_ID_MP3`, `Packet::new(0, Default::default(), Default::default(), frame_slice)`, `copy_to_slice_interleaved::<i16>`). **Never** reset the decoder on `frame_start != expected_next_ptr` if the guest reuses a fixed frame buffer — resetting every frame wipes the MP3 Layer III bit reservoir (`main_data_begin`) and outputs 100% silence. Reset **only** on explicit stream-open/seek markers (e.g., `skip_samples > 0`), and log `ok`/`nonzero`/`fallback`/`resets` counters to catch silent-decode regressions immediately.
- **Whole-Function Inline Wasm x87/Leaf Kernels**: For ultra-hot x87 helpers that normally trigger multiple `env.cpuHelper` host crossings (e.g., MSVC `_ftol` `0x63604c`: `fstcw`/`fldcw`/`fistp`/`fldcw`) or tight pointer-scan leaves (`0x580a92`), emit whole-function inline Wasm (`f64.load` from `TEB_BASE + FP_OFFSET + ((FP_TOP & 7) << 3)` -> `[-2^63, +2^63)` guard -> `i64.trunc_f64_s` -> ARM64 `fcvtzs`, pop `FP_TOP`, return directly) to eliminate both host boundary crossings and per-iteration checkpoint drain.
- **Global Dead-Flag Elimination & Acyclic Leaf Checkpoint Elision (`native_mode`)**: When profiles flatten into a long tail across thousands of functions, add opt-in intra-segment backward flag-liveness analysis (propagating across flag-preserving `mov`/`lea`/`push`/`pop`/`movzx`/`movsx` and eliding dead EFLAGS computation on `add`/`sub`/`and`/`or`/`xor`/`inc`/`dec`/`neg`/`shl`/`shr`/`sar`) plus omitting entry `block_checkpoint` on pure acyclic leaf functions (no loops, calls, external tail-jumps, or `rep` ops) and placing whole-function kernels before the entry checkpoint. On *The Sims 1*, this shrank `.wasm` by `-9.8%` (`53.53 -> 48.27 MiB`) and eliminated `_ftol`/`0x434ffd`/`0x634c24` from Top 25 with 0 upstream test regressions.
- **In-Place `Surface_Blt` Self-Blit & Zero-Copy `ReadFile`**: Camera panning scrolls the backbuffer via self-blit (`source_id == dst_id`). Failing to handle `source_id == dst_id` inside the `lazy_unlock` fast-path triggers `sync_surface_from_guest` + `source.cloned()` + `Rc::make_mut` (~3 MiB copied + 960 KiB alloc per blit); implement direction-aware `copy_within` (`dr.top <= sr.top` top-down, `dr.top > sr.top` bottom-up) directly in guest RAM (`0.255 -> 0.115 ms/call`). In `ReadFile`/`SetFilePointer`, defer `HashMap` link checks to write ops only and read directly into `process.slice_mut` to avoid per-call `[0u8; 4096]` stack zeroing and double copies.
- **Verify Kernel Emission in `.cwasm` & Track `tid=1` Wall-Time Breakdown**: Wasmtime AOT symbols follow `wasm[0]::function[N]::guest_<va>` — verify every new kernel hook with `aarch64-linux-gnu-nm` + `aarch64-linux-gnu-objdump` for the expected `mov w4, #<op>` call (catches section-boundary FNV mismatches or missing `context.id` targets like `PACODE` immediately). In `--profile-boot`, track `tid=1` API exec/wait time separately from worker threads (`tid > 1` `SleepEx`) and divide by presented frame count to expose true per-frame Guest Wasm vs Host API ms/frame.
- **Primary `Rc::make_mut` Copy-Storm & Unused `PendingFrame` Churn**: When `present()` clones `Rc<Vec<u8>>` (`strong_count == 2`) and host 60 Hz pacing holds the pending frame, every dirty-rect `Surface_Blt` (and `src_in_guest` blit) into the primary surface triggers `Rc::make_mut` (`960 KiB` alloc + copy per blit). Clear `self.frame = None` after blit validation before mutating the primary surface, defer RGBA32 buffer reservation to the RGBA-only consumer (`take_frame()`), and double-buffer/recycle `FrameMailbox` `Vec<u8>`s.
- **Shared Tail-Jump Kernel Hooks (`ok=0`) & Hidden Acyclic-Leaf Yields**: A hot VA in `blockTrace` (e.g., `0x665540`) may be a shared tail-jump target (`in_funcAddrs == false`), not a function entry — verify against `meta.json` `funcAddrs` and hook the actual `jmp` callers (`0x665290`, `0x6652d8`), logging a `fallback` counter to detect silent guard rejections (e.g., `disjoint()` on interleaved buffers). Similarly, avoid yielding from a native kernel back to an acyclic leaf guest predicate (`577k` crossings disappear from `blockTrace` and hide in `Guest Wasm + dispatch` wall time); inline pure read-only predicates directly in the host kernel.
