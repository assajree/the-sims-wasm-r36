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
- Base ARM64 cross-compile Docker images on Debian 12 Bookworm (`rust:1.88-slim`, glibc 2.36 <= playOS Debian 13 Trixie glibc 2.41) with `gcc-aarch64-linux-gnu` + `libc6-dev-arm64-cross` + `binutils-aarch64-linux-gnu` + `lld`.
- **Cross-GCC `lld` Symlink & Env-Only `RUSTFLAGS` Trap**: Debian's `lld` package installs only `/usr/bin/ld.lld`, so `aarch64-linux-gnu-gcc -fuse-ld=lld` fails with `collect2: fatal error: cannot find 'ld'` unless you symlink both `/usr/bin/aarch64-linux-gnu-ld.lld` and `/usr/aarch64-linux-gnu/bin/ld.lld` -> `/usr/bin/ld.lld` in the Dockerfile. Pass `-C link-arg=-fuse-ld=lld` strictly via Docker `ENV` (`CARGO_TARGET_{AARCH64,X86_64}_UNKNOWN_LINUX_GNU_RUSTFLAGS`) — **never** hardcode it in `.cargo/config.toml` (breaks Windows MSVC / CI runners without `lld`), and verify via `aarch64-linux-gnu-readelf -p .comment <bin>` (`Linker: Debian LLD`).
- **Avoid ThinLTO Churn on `--features jit` Host Tools/Tests (`[profile.release-fast]`)**: When `[profile.release]` enables `lto = "thin"`, running `cargo test --release --features jit` or `cargo build --release --features jit --bin compile_guest` spends `4–9 min` running ThinLTO across Cranelift + `all-arch`. Define a separate `[profile.release-fast]` (`inherits = "release"`, `lto = false`, `codegen-units = 16`) for x86_64 `compile_guest`, `--features jit` tests, and optional `--fast` dev/debug ARM64 builds (keeps `target/release/` cache intact — **never** pass `--config profile.release.lto=false`), omit `--features jit` when building x86_64 headless `sims-native-host` for `.cwasm` runs, and keep default `--release` (`lto = "thin"`) for R36H FPS benchmarks and releases.
- **Binary-Only Host Tests & Shared `wasm32` Verification**: Host crates without `src/lib.rs` fail `cargo test --lib` — run `cargo test --profile release-fast --features jit --bin <host>` instead, mounting the shared `/cargo-cache` volume (`RUSTUP_HOME=/cargo-cache/rustup`, `CARGO_TARGET_DIR=/cargo-cache/target`). Whenever editing shared runtime crates (e.g., adding `std::thread` worker pools), gate OS threads behind `#[cfg(not(target_arch = "wasm32"))]` and verify `cargo check -p <runtime-crate> --target wasm32-unknown-unknown`.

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

## 6. R36H 2-Stage Deployment & Non-Interactive SSH
- **2-stage deploy**: Push only the native binary + `.cwasm` + compact metadata + PE executables first and run a 5s headless smoke test on R36H (`Module::deserialize_file` + entry) *before* transferring multi-GB game data. For 10,000+ small files, prefer SD card reader or uncompressed `tar` over raw LAN TCP instead of `rsync` over SSH.
- **Check running process before deploy**: Before `scp`-ing binaries or `.cwasm` to R36H, check whether the target executable is still running using **`pidof <binary_basename>`** (e.g. `pidof sims-r36h.aarch64`). **Never** use `pgrep -f <bin>` (matches the SSH `bash -c` command line itself) or `pgrep -x` on binary names `> 15` chars (Linux `/proc/<pid>/comm` truncates at 15 chars and silently returns 0 matches). If running, ask the user to exit the game first instead of overwriting files in-flight.
- **Without `sshpass`**: Use a temporary `0700` `SSH_ASKPASS` script with `SSH_ASKPASS_REQUIRE=force` and **`setsid -w`** (`-w` is mandatory so `setsid` waits for exit and captures stdout).
- **Fail-fast multi-step SSH/SCP scripts**: Always start multi-step deploy commands (`ssh` pre-check/backup -> `scp` -> `ssh` verify) with `set -euo pipefail` in the outer shell so transient Wi-Fi drops (`No route to host`) abort immediately instead of skipping backup/config steps.
- **Stale Static-IP `~/.ssh/config` Fallback**: If `ssh r36h` fails with `No route to host` after a router DHCP change, bypass the stale config entry via `ssh -F /dev/null -o ConnectTimeout=5 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -i ~/.ssh/id_ed25519 ark@playos.local`.
- **Transient mDNS Miss (`playos.local`)**: If `ssh ark@playos.local` fails with `Name or service not known`, resolve via `getent hosts playos.local` (or fallback `svvv.local`) and connect by resolved LAN IP before retrying.

## 7. Hardware-Composited Win32 `.cur` Overlay on KMSDRM
- **Root cause**: Win32 DirectDraw games (e.g., *The Sims 1*) rely on OS cursors (`LoadCursorFromFileA` -> `SetCursor` -> `ShowCursor`) and never draw the cursor into the framebuffer, leaving it invisible under KMSDRM (`SDL_ShowCursor(0)`).
- **Zero-upstream interception**: Intercept `user32.dll!LoadCursorFromFileA` in the native host dispatcher to decode `.cur` sprites (`1bpp` XOR+AND / `4/8/32bpp`) and return unique `HCURSOR` handles, while tracking `SetCursor` and `ShowCursor` (`visible && ever_set && active != 0`) so loading screens stay cursor-free and Neighborhood/gameplay cursors appear automatically.
- **60 FPS Screen-Pixel 1:1 GLES2 overlay**:
  - Skip redundant `glTexSubImage2D` uploads when `frame.seq == last_uploaded_seq` and use non-blocking `try_take_frame()` in the VSync loop so analog cursor movement stays at 60 FPS even when the guest renders at 5–7 FPS.
  - Render the cursor at **Screen-Pixel 1:1** (`sprite_px * scale` snapped with `.round()` on the `640×480` screen, `GL_NEAREST`, alpha-blended via `GL_SRC_ALPHA / GL_ONE_MINUS_SRC_ALPHA`, mapped through `uv_rect`) so edges stay razor-sharp in both `0.8×` fit and `1:1` zoom modes.

## 8. Boot I/O, Multi-Core LZ4 Warm-Start Snapshots & Stall-Safe DirectSound Audio
- **Read-only `mmap` I/O & Zero-Alloc Dispatch**: Avoid read amplification on `.far`/`.iff` random seeks by using read-only `libc::mmap` (`MMAP_POOL_CAPACITY = 96..128`), stack-buffered `ReadFile`, persistent `vfs_index_v1.json`, and stack `[u32; 16]` Win32 dispatch.
- **Multi-Core LZ4 Warm-Start (`SNAP_VERSION = 6`)**: Compress `Process`/`Kernel` (`postcard`) and `<= 2 MiB` non-zero 4 KiB RAM chunks in parallel via `lz4_flex` + `std::thread::scope`, keeping `SnapshotHeader` uncompressed; mark runtime-only fields `#[serde(skip)]` so positional `postcard` snapshots stay compatible without Cold Boot.
- **Vtable Modal Guard & Stall-Safe Audio**: Never guard auto-refresh with `gWinMgr + 0x24 != 0` alone (top-level neighborhoods also run inside `DoModal`) — inspect vtables against `BLOCKED_MODAL_VTABLES` and continuously reset the `1.2s` settle timer while a modal is open. Anchor looping DirectSound `GetCurrentPosition()` to `mixer::mix()`'s `buffer.read` (`<= 120 ms` clamp) and pause the host virtual clock across snapshot saves to prevent post-stall audio stutter.
- **Full Warm-Start & Audio Reference**: See [references/warmboot-and-audio.md](./references/warmboot-and-audio.md) for the complete runbook (SMS1 net no-op validation, `Select + L2` quiet KMSDRM pause & minimalist `SAVING...` OSD, `poll_while_saving`, and `[audio-track]` diagnostics).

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
- **Zero-Overhead GLES2 On-Screen Keyboard (OSK) & Shift-Safe Win32 Key Injection**: Implement handheld text entry 100% in `native-host` without touching `crates/runtime` or recompiling `.cwasm` by software-rasterizing a version-gated `600×234` RGBA8 panel (re-uploaded via `glTexImage2D` only on state changes, composited as 1 alpha-blended `GL_TRIANGLE_STRIP` quad in virtual `640×480` with `L1`/`R1` bottom↔top dock toggle and `.cur` cursor hidden while open). For shifted keys (uppercase `A–Z`, `_` = `Shift + VK_OEM_MINUS`), stagger `VK_SHIFT` down at `0 ms` → key down `+15 ms` → key up `+95 ms` → `VK_SHIFT` up `+115 ms` so `TranslateMessage` reliably observes the shifted state. On OSK open, always release held mouse buttons (`mouse_buttons = 0` + push mouse-up), clear held arrow pan keys, and zero `SmoothPanState` stick input so drags/pans never stick; keep `Select+Start` clean quit active while OSK intercepts gamepad events.
- **Combo-Guarded Default Binding Changes (`Select + R3` & Config 3-Site Sync)**: When moving a default button action (e.g., `R3` → `osk`) and preserving the previous action as a `Select + <btn>` combo (`Select + R3` → `zoom_1x1`), set `select_combo_used = true` on press so releasing `Select` does not fire its standalone action. In companion `<Stem>_Config.sh`, always update all 3 default sites (top-level `BTN_*` init, default preset case, and Reset Controls case) alongside `action_label()` and `pick_action_for_button()`.

## 12. RK3326 ARM64 AOT & Graphics Performance Tuning
- Keep all compiler optimizations (`native_mode`) and runtime fast-paths (`lazy_unlock`) **opt-in** so upstream tests stay green; prefer **whole-function native lifting** or **0-FFI inline Wasm** over per-span/per-row FFI calls.
- Profile active gameplay (`--profile-boot` + `tid=1` wall-time + `[ESP]` caller histograms) and verify every kernel in `.cwasm` (`aarch64-linux-gnu-objdump`) + real-`Sims.exe` Wasmtime differential tests + on-device ARM64 NEON tests.
- **Full AOT/NEON/Soundness Reference**: See [references/aot-kernel-tuning.md](./references/aot-kernel-tuning.md) for the complete runbook (register promotion, dead-flag elimination, zero-copy Guest-RAM D3D/DDraw & `Surface_Blt` self-blit, multi-core rasterizer RAII safety, `HOST_FLAGS_ADDR`, `build_segments` fallthrough traps, and whole-function lifting aliasing/signed-index/`_ftol`/non-masking test invariants).

## 13. Dual-Backend Sharded `wasm2c` (`.so`) & Host-Side C Overrides
- Keep Wasmtime `.cwasm` intact alongside `dlopen`-loaded `sims_guest.<arch>.so` for differential tests and backward compatibility; compile 256 shards strictly with `clang -O2` (`-mcpu=cortex-a35`, never `-O3`) and `-fvisibility=hidden` so `.dynsym` exports only the host ABI (`<10 ms` `dlopen`) and `.so` stays ~half the `.cwasm` size (`42 MiB` vs `79 MiB`).
- Link `overrides/src/*.c` into the open-source host binary (`build.rs` gated to `CARGO_CFG_TARGET_OS == "linux"` so Windows MSVC builders stay unaffected) and push function pointers into `.so` at load time so C edits never require rebuilding `.so`.
- **Full `wasm2c` Glue & Override Pitfalls Reference**: See [references/wasm2c-overrides.md](./references/wasm2c-overrides.md) (Debian 12 WABT `1.0.42` OpenSSL 3, `SA_SIGINFO | SA_NODEFER` + `RTLD_NODELETE` signal chaining, `SIMS_LONGJMP_HOST_ERROR` nested unwind safety, `t_unwind_buf` suspension across Rust callbacks, atomic `mem_committed` in `wasm_rt_grow_memory`, `resume_next == 0` snapshot guard, and incremental `.patch.stamp` invalidation).
