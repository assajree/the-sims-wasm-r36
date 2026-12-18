# KNOWLEDGE.md — The Sims 1 (Complete Collection) Reverse Engineering & Port Architecture

This document preserves all verified static reverse-engineering evidence from `/mnt/d/Game/The Sims`, internal architecture analysis of [`NickStarlight/the-sims-wasm`](https://github.com/NickStarlight/the-sims-wasm), and empirical Phase 0 compilation benchmarks so subsequent sessions can immediately implement the native ARM64 host without repeating discovery.

---

## 1. Target Game Binary & Asset Inventory (Observed Facts)

Source inspected: `/mnt/d/Game/The Sims` (total size: **`3,491.49 MiB`** / `3,661,095,586` bytes).

### 1.1 Asset Footprint Breakdown
* `.far`: `90` files, `2,258.50 MiB` (primary game archives — Expansion 1–7, `UIGraphics.far`, `GameData`)
* `.mp3`: `141` files, `469.99 MiB` (background music)
* `.iff`: `1,874` files, `457.80 MiB` (objects, SimAntics BHAV bytecode, `STR#` localization, lots, `Ranger*.iff`)
* `.bmp`: `1,318` files, `86.59 MiB`
* `.jpg`: `3,865` files, `29.75 MiB`
* `.skn`: `515` files, `19.52 MiB` (3D character meshes)
* `.xa`: `240` files, `15.55 MiB` (EA XA compressed voice/SFX)
* `.avi`: `12` files, `7.35 MiB` (intro videos — skippable via `-skip_intro`)

### 1.2 Core Native PE32 Binaries

| File | Size (Bytes) | SHA-256 | Notes |
| :--- | ---: | :--- | :--- |
| `Sims.exe` | `3,043,328` | `6e598c22512a24659cbd0e533306abf3129733d67b1d120916b1b6b1581e29f2` | **Complete Collection v1.9.1.0** (`VS_FIXEDFILEINFO` @ `0x2e5e54`, build `Sep 25 2003, 14:23:46`). Unpacked No-DVD (identical to `No-DVD/Sims.exe`). **Exact SHA-256 match** with `crates/compiler/profiles/complete-collection.json`! |
| `Sims Backup.exe` | `3,043,328` | `684fae6abdc8f424e78959071da4c0bd42c5816f44bd1cc743bf2fec1ffe5fa1` | Patched by `Sims1WidescreenPatcher` — differs from `Sims.exe` by only **4 bytes**: `0xf485b` (`800 → 1920`) and `0xf4862` (`600 → 1080`). Do not use for R36H. |
| `gimex.dll` | `835,628` | `b7aa8b1af037c7ffc2dd57f15b1c318fd0d928ce389cf26ea85134a9e82442e3` | EA GIMEX image/codec DLL (`22` named exports, loaded dynamically at base `0x10000000` by `sims-compiler`). Imports `KERNEL32`, `USER32`, `MSVFW32`, `ijl10.dll`. |
| `ijl10.dll` | `137,728` | `c04f5ad4d3b34f7cbbb16853d924d005655035cd037af5b02d8c63fab02abea6` | Intel JPEG Library 1.0 (mapped at `0x10100000` by `sims-compiler`, 3 exports used by `gimex.dll`). |

### 1.3 `Sims.exe` PE Sections & Complexity Metrics
* Architecture: x86 PE32 (`0x14c`), `ImageBase = 0x400000`, `EntryRVA = 0x238274` (`VA 0x638274`), `SizeOfImage = 0x30d39e`.
* No TLS callbacks, no delay-load imports, no SafeDisc encryption:
  * `.text`: `VA 0x00401000`, `VSize 0x263b29` (`2.39 MiB`), entropy `6.68`
  * `PACODE`: `VA 0x00665000`, `VSize 0x0c8c` (`3.2 KiB`), x87 FPU / audio code
  * `.rdata`: `VA 0x00666000`, `VSize 0x59397`
  * `.data`: `VA 0x006c0000`, `VSize 0x45364`
  * `LBMPEG_D`: `VA 0x00707000`, `VSize 0x0400` (MP3 decoder data)
  * `.rsrc`: `VA 0x00708000`, `VSize 0x534a`
* Static imports: **258 functions across 9 DLLs**: `KERNEL32` (143), `USER32` (72), `GDI32` (19), `WINMM` (6), `IMM32` (5), `ADVAPI32` (5), `ole32` (3), `VERSION` (3), `SHELL32` (2).
* Dynamic DLLs & COM interfaces (verified via GUIDs in `.rdata`):
  * DirectDraw 2/4/7: `IID_IDirectDraw2/4/7` (`VA 0x677318..0x677338`, `DDRAW.DLL`)
  * Direct3D 1/3 Immediate Mode: `IID_IDirect3D`, `IID_IDirect3D3`, `IID_IDirect3DRGBDevice` (`VA 0x6772a8..0x6772c8`)
  * DirectSound / 3D: `IID_IDirectSound3D`, `IID_IDirectSound3DListener` (`VA 0x677238..0x677248`, `dsound.dll`), plus built-in MP3 (`cHitMp3DecoderDataSource`) & XA (`cWaveXA`)
  * DirectShow: `CLSID_FilterGraph` (`VA 0x689000`, `cTSSndDShow`)
  * DirectInput: `DINPUT.DLL` (`DirectInputCreateA` @ `0x2d7b0c`)

### 1.4 Hardcoded Resolution & `UIGraphics` Structure
Disassembly at `VA 0x4f4858..0x4f4898`:
```asm
4f4858: mov DWORD PTR [ebp-0x10], 0x320   ; default width  = 800
4f485f: mov DWORD PTR [ebp-0x20], 0x258   ; default height = 600
4f486a: push 0x6cad20                     ; "r1024x768"
4f4872: call 0x5d6516                     ; CLI flag check
4f487e: mov DWORD PTR [ebp-0x10], 0x400   ; 1024
4f4885: mov DWORD PTR [ebp-0x20], 0x300   ; 768
4f4890: push 0x6cad14                     ; "3dhardware"
```
* **No native `640×480` mode exists.** The minimum supported resolution is `800×600` (exact 4:3 — downscales 0.8× cleanly onto R36H's `640×480` screen without letterboxing).
* `UIGraphics/UIGraphics.far` (`55,196,910` bytes, `FAR!byAZ` v1, `794` entries) retains all original `800×600` assets untouched.
* The 17 loose `1920×1080` / `1920×100` BMPs under `UIGraphics/*/` (from `Sims1WidescreenPatcher`) override `UIGraphics.far` when present and **must be ignored** by the R36H native file layer.

### 1.5 Native Thai Localization Architecture (`Sims.exe`)
* `Sims.exe` natively supports Thai via `SIMS_LANGUAGE=Thai` / `-lThai` (`kRes_LanguageThai = 19` in `UIGraphics/Res_Languages.h`).
* Unlike Latin languages (which use embedded bitmap fonts via `cTSFont`), Thai uses class `cTSDBFontThai` (RTTI at `0x2d9dd4`), which decodes Windows-874 (`CP874` / TIS-620) strings from `.iff` `STR#` chunks and renders glyphs through Win32 GDI (`CreateFontA` + `CreateDIBSection` + `DrawTextA`).

### 1.6 `gWinMgr` & `cWinBase` Dialog / Button Layout (`Sims.exe` v1.9.1.0)
* `gWinMgr` (`0x006f_e8f4`): `+0x24` = `modal_cur`, `+0x28` = `modal_root`, `+0x2c` = `root_win` (parent of modeless popups & HUD).
* `cWinBase`: `+0x0c..+0x1c` = `screen_rect` (`left, top, right, bottom` i32), `+0x38` = children doubly-linked list sentinel (`next=[node+0x00]`, `child=[node+0x08]`), `+0x9c` = `flags` (`0x01`=visible, `0x02`=enabled; e.g. `0x4053` on active buttons — bit `0x80` is NOT required).
* Buttons, Tutorial & Help Dialog: `cTSWinButton` (`0x0067_5ccc`) and `cWinButton` (`0x0067_3ff4`) share `slot 76` (`0x005e_4f36`), while `cTSWinButton` overrides `slot 57` (`0x005e_435e` != `cWinBase` `0x005d_d76b`, leaving `slot 75` passthrough). The in-lot Tutorial popup uses `cWinPictureDialog` variant `0x0066_6ddc` (shares init `0x0052_3606` with `0x0066_cd10`), whereas the Help System dialog uses `cWinHelp` (`0x0066_b928`, `0x0066_b8f8`) or a `cTSWinGenDlg`/`cTSWinDlg` wrapper containing `cTSWinTextList` (`0x0067_5734`; `+0xec`=`top_index`, `+0xf0`=`row_height`, `+0xf4`=`sub_pixel_offset`, `+0xf8`=`selected_index`, initialized to `-1` and populated asynchronously after open) and `cTSWinScrollbar` (`0x0067_5aac`, `0x0067_5ac8`).

---

## 2. Upstream `the-sims-wasm` Architecture & Host ABI

Repository: `NickStarlight/the-sims-wasm` (License: **WTFPL**).

### 2.1 Crate Structure & Separation
* `crates/compiler` (`64` files, `9,660` LOC Rust): Pure Rust x86→WASM compiler (`iced-x86` + `wasm-encoder` + `wasmparser` + `object`). **Zero browser dependencies** when `browser` feature is disabled (`default = []`).
* `crates/runtime` (`125` files, `18,518` LOC Rust): Pure Rust Windows compatibility layer (`symphonia` MP3, `libm`, `object`, `crc32fast`, `unicode-normalization`, `time`, `serde`). **Zero browser dependencies** with `default = []`.
  * Implements 14 DLL manifests: `kernel32`, `user32`, `gdi32`, `ddraw`, `dsound`, `dinput`, `quartz`, `imm32`, `ole32`, `winmm`, `advapi32`, `shell32`, `version`, `msvcrt`.
  * Includes full DirectDraw 1/2/4/7 surface/clipper/palette/blitter (`graphics/raster.rs`) AND a pure-Rust **Direct3D 1/2/3 software rasterizer** (`graphics/d3d/`, 16 files ~2,400 LOC).
  * Includes cooperative wait/lock scheduler state machine (`kernel/scheduling.rs`, `kernel/events.rs`, `kernel/synchronization.rs`).
* `web/` (`47` files, `6,195` LOC JS): Browser host — serves as the exact reference blueprint for `crates/native-host/`.

### 2.2 Compiled Guest WASM ABI (Contract for `crates/native-host`)
* **Pure WASM 1.0 MVP opcodes only** (`crates/compiler/src/wasm/opcodes.rs`) — no SIMD, no GC, no multi-memory, no exception-handling proposal.
* **Guest Linear Memory**: Imported `WebAssembly.Memory` starting at `256` pages (`16 MiB`), max `32768` pages (`2 GiB` logical). `sims-runtime` accesses memory exclusively through the `GuestMemory` trait (`crates/runtime/src/memory.rs`) — on native Wasmtime, wrap `&mut [u8]` from `wasmtime::Memory::data_mut` directly!
* **Fixed Memory Addresses & Constants** (from `web/runtime/linker.js`, `machine.js`, and `build_cache/sims_guest.json`):
  * `API_BASE = 0x800000` (import thunk address table)
  * `tableAddr = 0xa00000` (indirect call dispatch table)
  * `trampBase = 0x463bb` (function table offset for API trampolines; capacity `16384` slots, slot index = `binding_index + 16`)
  * `TEB = 0x1f000000`, initial stack base `0xeff010`
  * `entry = 0x00638274`
  * `gimex.dll` base = `0x10000000`, `ijl10.dll` base = `0x10100000`
* **16 Imported Mutable `i32` Register Globals** (`web/runtime/machine.js`):
  `eax`, `ecx`, `edx`, `ebx`, `esp`, `ebp`, `esi`, `edi`, `flags`, `fp_top`, `fp_status`, `trap_va`, `call_target`, `resume_next`, `actual_return`, `teb_base`.
* **Display Output**: Single packed framebuffer (`RGB565` 16-bit or `RGBA` 32-bit, `800×600`) read out via `Process` frame presentation (`web/display/frame-output.js` & `frame-renderer.js`).
* **Audio Output**: Stereo `f32` PCM pull model (`render(left: &mut [f32], right: &mut [f32], rate: u32)`) directly from `crates/runtime/src/audio/mixer.rs` — plugs directly into SDL2 audio callback / ALSA.
* **File I/O**: Lazy `FileReader` callback (`process.add_file_reader` equivalent in `crates/runtime/src/files/`) — on Linux, map directly to `std::fs::File` (`pread`) so 3.4 GiB of `.far` files consume near-zero RAM.
* **Scheduling (No JSPI on Native)**: Browser uses `WebAssembly.Suspending` (JSPI) only because JS workers cannot block. On Native Rust/Wasmtime, `Sleep`/`WaitForSingleObject`/`EnterCriticalSection` can either run cooperatively via host yields or real OS threads/condvars synced with `crates/runtime/src/kernel/scheduling.rs`.

### 2.3 Thai Localization Blockers in Upstream `crates/runtime` (Resolved in Phase 2.2)
Upstream originally enforced English Windows-1252 in **3 exact locations** (all resolved on branch `r36h-port`):
1. `crates/runtime/src/kernel/text.rs` & `startup.rs`: Added complete `CP874` (TIS-620 / Windows-874) decode/encode tables and dynamic `ansi_codepage` (`874`/`1252`) across `MultiByteToWideChar`, `WideCharToMultiByte`, `GetACP`, `GetOEMCP`, `IsValidCodePage`, and `GetCPInfo`.
2. `crates/runtime/src/kernel/locale.rs`, `mapping.rs`, `information.rs`: Added `0x41e` (`Thai`) support in `GetStringTypeA/W` (classifying Thai Unicode `U+0E01..U+0E5B`), `LCMapStringW`, `GetUserDefaultLCID`, and `GetLocaleInfoA/W`.
3. `crates/runtime/src/gdi/` & `crates/runtime/src/user/text_measure.rs`: Split `Gdi::Context` `SelectObject` into per-object-kind slots (`selected_bitmap`, `selected_font`, `selected_brush`, `selected_pen`), stored full `CreateFontA` `FontSpec`, added top-down/bottom-up `1/4/8/16/24/32bpp` `Bitmap::blit_text`, and exposed a pluggable `#[serde(skip)]` `TextRenderer` trait implemented in `crates/native-host/src/thai_font.rs` (`rustybuzz` + `ab_glyph_rasterizer` + `NotoLoopedThai-{Regular,Bold}.ttf`).

### 2.4 Performance Hotspots & Existing Kernels
* Upstream Chrome desktop benchmark (`benchmarks/README.md`): Camera-pan = **`36.8 FPS`** (`p95 = 61.8 ms`), **`78.56%`** CPU self-time in translated guest code, **`3.99%`** in `sims-runtime`.
* Existing compiler-recognized optimized kernels (`crates/compiler/src/translate/kernels.rs`):
  * `0x498830` (1147 B) — 16-bit RGB565 alpha compositor (hottest guest function)
  * `0x499b54` (1137 B) — 16-bit RGB565 compositor variant
  * `0x5b8dba` (57 B) — String hash
  * `0x434ffd` (53 B) — Geometry loop
* On R36H (`RK3326` Cortex-A35 @ 1.3 GHz), replacing these hot kernels with **Native ARM64 NEON host calls** (Phase 3) is the primary lever for smooth 30+ FPS camera panning.

---

## 3. Phase 0 Empirical Benchmark Results (Verified 2026-12-02)

Executed in Docker (`rust:1.88-slim`, `/mnt/d/Game/The Sims` mounted `:ro`):

| Check | Result | Verified Measurement |
| :--- | :---: | :--- |
| `sims-compiler` (`Sims.exe` + `gimex.dll` + `ijl10.dll`, `18,777` roots) | **PASS** | **`9.85s`**, **`25,530` functions**, `258` imports, **`62.23 MiB`** (`65,248,909` B) `.wasm`, `680` diagnostics (`gimex.dll`: `0`, `ijl10.dll`: `27`, `Sims.exe`: `653` mostly `PACODE` @ `0x665xxx`) |
| `sims-runtime` native Linux tests (`cargo test -p sims-runtime`) | **PASS** | Unit tests: **`217/217`** (`0.74s`, 2 ignored); Integration (`process.rs`): **`19/19`** (`0.01s`) |
| `wasm-validate` (`wabt`) | **PASS** | Strict WASM 1.0 MVP validation passed with 0 errors |
| `wasm2c` (`wabt`) | **REJECTED** | Exceeded **`675 MiB`** generated C after 3m30s (unfinished) — ruled out |
| `wasmtime 51.0.0 compile --target aarch64-unknown-linux-gnu -O opt-level=2` | **PASS** | **`417.7s`** (`6m 57s`, peak `1.64 GiB` RAM) → **`137 MiB`** ELF ARM64 (`sims_guest.aarch64.cwasm`) |

### `sims_guest.aarch64.cwasm` ELF Section Breakdown (`readelf -SW`)
* `.text` (ARM64 machine code): **`98.6 MiB`** (`0x62a0000`) — comparable to `nfsu2.aarch64.v10` (`87.3 MB`), demand-paged via `mmap` on Linux (~20–40 MiB active RSS).
* `.wasmtime.addrmap`: **`23.05 MiB`** (`0x170e356`) — removable via `-C address-map=n` in release builds (~100 MiB total `.cwasm`).
* `.eh_frame`: `5.58 MiB` | `.symtab` + `.strtab`: `4.92 MiB` | `.wasmtime.traps`: `1.89 MiB` | `.wasmtime.exceptions`: `0.96 MiB`.

All 3 prebuilt Phase 0 files are staged in `build_cache/` (`sims_guest.wasm`, `sims_guest.aarch64.cwasm`, `sims_guest.json`).

---

## 4. Phase 1 Empirical Findings & Real R36H Hardware Baseline (Verified 2026-12-02)

### 4.1 Additional Reverse-Engineering Discoveries
* **`SIMS_OTHERLANGUAGE` Precedence Trap (`Sims.exe` @ `VA 0x4f2e89`)**: `Sims.exe` queries registry key `SIMS_OTHERLANGUAGE` **before** `SIMS_LANGUAGE`, and skips reading `SIMS_LANGUAGE` entirely if `SIMS_OTHERLANGUAGE` is present. Because upstream `complete-collection.json` seeds `SIMS_OTHERLANGUAGE = "UKEnglish"`, the native host **must strip `SIMS_OTHERLANGUAGE`** so `--lang` (`SIMS_LANGUAGE`) is authoritative for both `USEnglish` (`Other/setup.bmp`) and Phase 2 `Thai` (`Other/setupth.bmp`).
* **Complete Widescreen Override Inventory (`UIGraphics/`)**: In addition to the 17 loose `1920×1080` / `1920×100` BMPs, `/mnt/d/Game/The Sims/UIGraphics/cpanel/Backgrounds/TallSubPanel.TGA` is `1920×150` and `UIGraphics/Other/setup.bmp.bak` is a `1920×1080` backup. `files.rs` skips all `.bmp`/`.tga` > `1024×768` and `.bak` under `UIGraphics/`, **except** `UIGraphics/Other/setup*.bmp` (`1920×1080` `BI_RLE8` 8-bit BMPs containing centered `800×600` Makin' Magic / Thai splash artwork at `(560, 240, 1360, 840)`), which `files.rs` losslessly decodes and center-crops back to `800×600`.
* **Wasmtime 51 AOT Feature Parity**: Precompiled `.cwasm` artifacts produced by the default `wasmtime 51.0.0 compile` CLI record GC (`gc-copying`), `threads`, `component-model-async` (`concurrency_support`), and `stack-switching` in `.wasmtime.engine`. Runtime-only hosts (`default-features = false`, zero Cranelift) must enable those runtime-side features to pass `Module::deserialize_file`.

### 4.2 Verified Runtime & Physical R36H Measurements

| Environment | Metric | Observed Value |
| :--- | :--- | :--- |
| **x86_64 Headless AOT** (`sims_guest.x86_64.cwasm`, runtime-only) | Metadata (`204 KiB`) + `.cwasm` `mmap` | `3.59 ms` + `8.85 ms` (`26.8 MiB` pre-entry RSS) |
| **x86_64 Headless AOT** | Boot to Neighborhood 1 | **`~56.8s`**, steady RSS **`229.1 MiB`** (peak `239.6 MiB`), `audio_peak = 0.4874` |
| **ARM64 Binary** (`build_cache/sims-r36h.aarch64`) | Size / ABI / Cranelift | **`5.1 MiB`** stripped, `ELF64 AArch64`, `GLIBC <= 2.34`, `0` Cranelift symbols, dynamic `dlopen("libSDL2-2.0.so.0")` |
| **Physical R36H** (`playOS` Kernel `4.4.189`, RK3326) | Display / Audio / Gamepad | `SDL2 KMSDRM` `Mali-G31` (`GLES 3.2 v1.r13p0`), `44100 Hz 2ch f32` ALSA, `GO-Super Gamepad` |
| **Physical R36H** (`playOS`, live Neighborhood 1) | Pre-entry / Steady RSS / Swap | Pre-entry **`4.74s`** (`160.5 MiB`), Neighborhood RSS **`320.6 MiB`** (**`0 MB` swap**, `564 MB` available) |
| **Physical R36H** (`playOS`, live Neighborhood 1) | Baseline FPS (pre-Phase 3 NEON) | **`3.4 – 7.0 FPS`** (`275,986` yields during boot/idle — primary Phase 3 optimization target) |

---

## 5. Phase 2.2 Native Thai Localization Measurements (Verified 2026-12-03)

* **Zero-Sysroot Pure-Rust Shaper/Rasterizer**: `crates/native-host/src/thai_font.rs` uses `rustybuzz` (`0.20`, OpenType GSUB/GPOS Thai mark positioning) + `ab_glyph_rasterizer` (`0.1`) with `NotoLoopedThai-Regular.ttf` / `Bold.ttf` — zero C FreeType/HarfBuzz dependencies, zero new Cargo deps in upstream `crates/runtime`.
* **Snapshot Compatibility**: `TextRenderer` is `#[serde(skip)]` and preserved across `Kernel::restore_snapshot()`; `SNAP_VERSION` bumped `2 → 3` due to new `Kernel` (`ansi_codepage`, `lcid`) and `Gdi` (`selected_*`, `FontSpec`, `Bitmap`) fields.
* **Verified Test Matrix**:
  * `cargo test -p sims-runtime`: **`218/218`** unit tests (including `CP874` roundtrip & Thai `CTYPE1`) + **`19/19`** integration tests pass.
  * Headless Docker `:ro` (`--lang Thai`): `UIGraphics/Other/setupth.bmp` auto-cropped to `800×600`, crisp Thai `DrawTextA` captions with proper combining vowels/tone marks, boots to Neighborhood 1 at **`272.2 MiB` RSS** (0 crashes).
  * ARM64 Cross-Compile (`build_cache/sims-r36h.aarch64`): **`6.2 MiB`** stripped, `ELF64 AArch64`, `NEEDED = [libgcc_s.so.1, libm.so.6, libc.so.6]`, `Max GLIBC = 2.34`, `0` Cranelift symbols.
  * Physical R36H (`ark@playos.local`): Deployed to `/roms/ports/sims/` with `SIMS_LANG="Thai"` + `fonts/NotoLoopedThai-{Regular,Bold}.ttf`; visually verified crisp Thai rendering on the 3.5" `640×480` display (note: default font size appears slightly small after `800×600 → 640×480` downscale — tunable via `SIMS_FONT_BOOST` or future scaling improvements).

---

## 6. Phase 3–4 Summary & Native C Recomp (`wasm2c`) Reference (M1–M2)

> [!NOTE] Archived Phase 3–4 & M3.1–M3.15 Logs
> Complete chronological Phase 3–4 optimization logs (`M3.1–M3.15`: D3D/DDraw zero-copy, MP3 offload, `op=1..=45`, `native_mode` compiler passes, `SmoothPan`, `DynamicPanLOD`, `warmboot.snap` v6, and `playfe` packaging) are archived in **[`plans/archive-phase1-4.md`](./plans/archive-phase1-4.md)**.

### 6.1 Sharded `wasm2c` `.so` & Host-Side C Override Layer (M1–M2)
* **Dual-Backend Architecture (`scripts/build_wasm2c_so.sh`, `overrides/`)**:
  * `sims_guest.wasm` is split via `wasm2c --num-outputs=256 -n simsguest`, compiled with `clang -O2 -fPIC -fvisibility=hidden` (`-mcpu=cortex-a35` on ARM64, **never `-O3`**, `0` LSE, `GLIBC <= 2.34`), and linked with `ld.lld -shared` → **`42 MiB`** `sims_guest.aarch64.so` (`43 MiB` `x86_64.so`), `dlopen` in `~68–100 ms`.
  * `overrides/runtime/wasm2c_glue.c` enforces `WASM_RT_MEMCHECK_GUARD_PAGES=1` over `SharedGuestMemory` with chaining `SA_SIGINFO | SA_NODEFER` signal handlers, `SIMS_LONGJMP_HOST_ERROR` (`0x4000`) nested unwind isolation, and live atomic `mem_committed`.
  * Host-side C + ARM64 NEON overrides (`overrides/src/*.c`, Linux-gated in `crates/native-host/build.rs` with `-mcpu=cortex-a35` on `aarch64`) are pushed into `g_sims_overrides[]` at load time, guarded on `REG_RESUME_NEXT(ctx) == 0` for Snapshot v6 safety, and share `KernelHost` (`op=1..=45`) with zero FFI overhead.

### 6.2 Verified `Sims.exe` Reverse-Engineering Findings (Milestone 2)
* **Inlined Shade LUT (`0x00438f12`, `overrides/include/sims_shade_lut.h`)**:
  * `g_shift` at `0x006c66ec` (guard `(g_shift & 31) >= 2`); LUT span `0x006edef8..0x006ef198` (`0x12a0` B): `B_SHADE` (`+0x000`, `1024 B`), `G_SHADE` (`+0x400`, `2048 B`), `R_SHADE` (`+0xc00`, `1024 B`), `B_PACK` (`+0x1000`, `u8`), `G_PACK` (`+0x1020`, `u16`), `R_PACK` (`+0x10a0`, `u16`).
* **Row Decoder Vtables (`0x004b7808`, `overrides/src/sprite_cutout.c`)**:
  * `0x00668958` (`Spr2RleDecoder`): `0x4ba5c5` (8-bit row decode) and `0x4ba71b` (skip rows).
  * `0x00668970` (`RawRowDecoder`): `0x49badc` (`*out = cur; cur += stride; return 1`) and `0x49baf0` (`cur += stride * n`).
  * Helper globals/constants: `0x6c74cc` (Z mask scratch), `0x6f03d4` (color scratch), `0x6f034c` (alpha scratch), `0x6683b0` (`255.0`), `0x667270` (`0.5`), `0x666748` (`1.0f`).
* **Registered C Overrides (`overrides/overrides.txt` — `11/11` slots across M1–M2.2)**:
  * **M1–M2 (`7` slots)**: `0x005b8dba` (`cdecl` 1 arg, `StringHash`), `0x004b6f85` (`cdecl` 8 args, unclipped shaded RLE), `0x004b738d` (`cdecl` 9 args, clipped shaded RLE), `0x004b7808` (`cdecl` 15 args, SPR2 cutout shaded), `0x0049f7a1` (`cdecl` 6 args, unclipped pal16 RLE), `0x0049fac2` (`cdecl` 7 args, clipped pal16 RLE), `0x004bcef1` (`cdecl` 8 args, `IsoZSpan` max `160` px with internal scratch `0x006f0678..0x006f090c`).
  * **M2.2 (`4` slots)**: `0x004bd1e9` (`iso_zspan_alpha_rev.c`, reverse-order Z-tested alpha/opaque RGB565 span with Cortex-A35 NEON path), `0x004bd781` (`iso_zsprite_flipped.c`, clipped flipped Z-alpha RLE with direct native C-to-C dispatch to `0x004bd1e9`, `vis < 0` clip guard & scratch/struct disjointness), `0x0049911a` (`rect_alpha_blend.c`, 2D RGB565 constant-alpha rect compositor with NEON copy/blend), `0x005cddcf` (`dirty_rect_add.c`, dirty-rect vector insert with bit-exact sequential `memmove` erase and 16-byte capacity alignment guard).
* **Audited & Intentionally Skipped**:
  * `0x005db0e6` (hot VA `0x005db10b`): `cGZWinMgr` dirty-window scan loop acquires `KERNEL32.dll!EnterCriticalSection` / `LeaveCriticalSection` (`0x666094`/`0x666098`) and invokes 7 virtual dispatches including `[vt+0xd4]` (UI Draw/Invalidate), making host C lifting unsafe for Snapshot v6 / re-entrancy.
  * `0x005cce97` (hot VA `0x005ccf3c`, `7.53–8.37%`): `cGZDirtyRectList::Optimize` calls Win32 `SetRect` + `HeapAlloc` and uses x87 FPU area/cost heuristics — skipped for soundness.

### 6.3 Verified Live R36H Milestone 2 & 2.2 Profiles (`r36h_m2_wasm2c_profile.log` / `r36h_m22_wasm2c_profile.log`)
* **M2 Baseline (`build_cache/r36h_m2_wasm2c_profile.log`, `110.48 s`, `1,662` frames)**: `op=43/44` `100,234` ok / `0` fb; `7/7` C overrides `165,819` fast hits / `0` fb; Play Dense Pan `14–18`, Buy Pan `20–22–26`, Pause Pan `16–20`, RSS `219.1–271.1 MiB`.
* **M2.2 Live R36H FPS (unprofiled)**: Pause **`59–60`** (brief `30+` dips), Buy **`53–59–60`**, Play **`44–50–58`** (PiP normal at **`10–12`**), Pause Pan **`16–18–20`**, Buy Pan **`16–18–24`** (`19.6–21.8` log avg), Play Dense Pan **`8–12–16`** (`13.6–19.2` log avg), RSS **`219.1–275.5 MiB`**.
* **M2.2 Profile Verification (`build_cache/r36h_m22_wasm2c_profile.log`, `114.99 s`, `1,907` frames, `0` traps)**:
  * `op=41` (`IsoZMaskDrawWhole`): **`60,205` ok, `0` fallbacks (`mask=0x0`)**; `op=42` (`IsoMaskedDrawWhole`): **`24,982` ok, `0` fallbacks (`mask=0x0`)**; `op=32` (`Spr2DecodeRow`): **`0` calls** (down from `72,346`); `op=43/44`: **`137,184` ok, `0` fallbacks**.
  * `11/11` C overrides: **`293,179` fast hits** (`0` fallbacks across all 10 render/hash overrides: `0x004bcef1` `50,610`, `0x0049fac2` `31,679`, `0x004bd1e9` `29,811`, `0x004b738d` `20,320`, `0x005b8dba` `12,034`, `0x004bd781` `4,760`, `0x0049f7a1` `2,320`, `0x004b6f85` `2,170`, `0x004b7808` `670`, `0x0049911a` `36`; `0x005cddcf` `138,769` fast hits / `5,578` clean capacity-grow fallbacks).
  * **CPU Recomp Ceiling Confirmed**: Top 25 Guest VAs are now flat (`#1 0x005ccf3c` `8.37%`, `#2 0x0049e219` `4.20%`, `#3 0x005db10b` `4.02%`, all others `<= 2.01%`), while native Rust/NEON kernels alone consume **`14.20 ms/frame`** (`23.6%` of wall; `op=44` alone `6.57 ms/f`) + D3D/DDraw host APIs `4.11 ms/f` — confirming **Milestone 3 (True Curved-HUD 60 FPS GPU Smooth Pan)** is the right next architectural step.

---

## 7. Build Toolchain Speedup (Verified 2026-12-05 / 2026-12-08 on Linux Docker Host)

* **Wasmtime 51 `parallel-compilation` (`crates/native-host/Cargo.toml`, `compile_guest.rs`)**: Enabling `"wasmtime/parallel-compilation"` under the host-only `jit` feature + `config.parallel_compilation(true)` cut 8-core ARM64 `.cwasm` AOT (`89.33 MiB`) to **`38.39s`** (`46.47s` total) with **bit-exact** output (`0` Cranelift in `--no-default-features`).
* **Docker `lld` Linker (`docker/Dockerfile.aarch64`, `docker/build-aarch64.sh`)**: Symlinks `aarch64-linux-gnu-ld.lld` & `/usr/aarch64-linux-gnu/bin/ld.lld -> /usr/bin/ld.lld`, passes `-C link-arg=-fuse-ld=lld` via Docker `ENV` (never `.cargo/config.toml`), producing **`6.9 MiB`** stripped `sims-r36h.aarch64` (`GLIBC <= 2.34`, `0` Cranelift).
* **Fast Profile (`[profile.release-fast]`, `lto = false`, `codegen-units = 16`)**: Cuts `cargo test --profile release-fast --features jit` compile from `4m 03s` → `26.37s` and `compile_guest` to `3.42s`, keeping `--release` (`lto = "thin"`) intact for R36H benchmarks and releases.

---

## 8. True Parallel Cold-Boot Prototype Findings (Archived on `exp/parallel-cold-boot`)

* **Experiment Scope (`exp/parallel-cold-boot`, commit `9d15d67`)**: Prototyped running `tid=1` (loading UI/marquee) and `tid>1` (`.far`/asset loader) concurrently on separate CPU cores during `!loader_finished` behind `--parallel-cold-boot` / `SIMS_PARALLEL_COLD_BOOT="0"`, using `core_lock: Mutex<()>` around host dispatches, `16 ms` main-thread pacing, and a quiesce barrier (`parallel_unparked_guests == 0`) to hand off back to cooperative `TurnScheduler` + `cs_mirror` before entering Neighborhood 1 / saving `warmboot.snap`.
* **Empirical A/B Results (`sims_guest.{x86_64,aarch64}.so`, `--cold-boot-mode fast`, `--no-audio`)**:
  * **x86_64 Headless (warm cache)**: Cooperative reached Neighborhood 1 at **`15.98s`** (`~7 FPS` loading) vs Parallel at **`20.07s`** (`~52 FPS` loading, `0` traps, clean `warmboot.snap` save & `497.8 ms` restore).
  * **Real R36H (`RK3326`, `--headless-seconds 110`)**: Cooperative reached Neighborhood 1 at **`83.93s`** (`~12.8 FPS` loading, RSS `387.6 -> 235.9 MiB`) vs Parallel **`~58 FPS`** loading (`6,195 frames`, `0` traps) **but did not finish within `110s`** (projected `~150s`, `~1.85×` slower).
* **Root Cause & ARM64 Risks**:
  * **DDR3L Bandwidth & `core_lock` Contention**: `tid=1` blitting `Surface_Blt` at `~58 FPS` contends heavily with `tid=3` on both `core_lock` and RK3326 DDR3L memory bandwidth, nearly doubling total cold-boot time.
  * **ARM64 Weak Memory Model**: Inline `Interlocked*` shims in `crates/compiler/src/translate/program/shims.rs` emit non-atomic `i32.load`/`i32.store` in precompiled `.so`/`.cwasm` artifacts without `dmb ish` barriers.
* **Decision**: Reverted from `r36h-port` and archived on `origin/exp/parallel-cold-boot`. Cooperative time-slice tuning (`SIMS_COLD_BOOT_MODE="fast"|"balanced"|"smooth"`) already delivers `28–33 FPS` loading at only `+4.1s` (`83.06s` vs `78.98s`) with zero concurrency overhead or ARM64 memory-ordering risk. Future re-attempts should test `50–66 ms` (`15–20 FPS`) pacing first before investing in splitting `ddraw` locks or atomicizing inline shims.

---

## 9. Multi-Core 2D Isometric Kernels Experiment (Archived on `exp/parallel-iso`)

* **Experiment Scope (`exp/parallel-iso`, commits `bf10cc8`, `bd8a598`)**: Prototyped opt-in 4-band horizontal parallelism (`--parallel-iso` / `SIMS_PARALLEL_ISO="0"`, 3 persistent hybrid-spin workers + calling thread in `iso_parallel.rs`) for `op=43/44` (`IsoFloorTile*`), `op=41` (`IsoZMaskDrawWhole`), and `op=28/29` (`IsoSpriteZBlit*`). Call-sequence audit confirmed deferred batching across guest returns is unsound because 11 C overrides and non-lifted guest code read/write `color_base`/`z_buf` directly and `IsoFloorTile` reuses `this` across tiles; synchronous per-call fork-join passed 100% bit-exact parity (`69/69` runtime-only, `79/79` jit + real `Sims.exe`, and on-device ARM64 NEON tests).
* **Empirical A/B Results on Physical R36H (`RK3326` @ 1.3 GHz, `performance` governor, 200-frame ABBA)**:
  * `op=44` `IsoFloorTileClipped` (68/f): `4.913 -> 5.034 ms/f` (**`-2.5%` slower**; vertical-stride DDR3L bandwidth-bound).
  * `op=43` `IsoFloorTileUnclipped` (4/f): `0.312 -> 0.347 ms/f` (**`-11.1%` slower**).
  * `op=41` `IsoZMaskDrawWhole` (32/f): `4.144 -> 3.395 ms/f` (**`+18.1%` faster**, run 1 `+31.8%`).
  * `op=29` `IsoSpriteZBlitClipped` (16/f): `2.099 -> 1.370 ms/f` (**`+34.7%` faster**, run 1 `+42.4%`).
  * `op=28` `IsoSpriteZBlitWhole` (6/f): `1.267 -> 0.701 ms/f` (**`+44.6%` faster**).
  * Warmboot Neighborhood 1 (`--profile-boot`): `63.48` vs `63.73 FPS`, peak `RSS = 212.8–212.9 MiB` (`<= 450 MiB`).
* **Decision (`NO-GO`)**: Archived on `origin/exp/parallel-iso` (not merged into `r36h-port`). Because `op=43/44` (51% of native kernel time) regresses on DDR3L bandwidth, enabling only the winning ops (`op=41 + op=28/29`, `4.01 ms/f` in `r36h_m22_wasm2c_profile.log`) saves only `~1.36 ms/f` (`~9.6%` of native kernels / ~`+0.38 FPS`), below the `>= 15%` Go threshold and not worth 3-core spin power/heat. If revisited later, cherry-pick only `op=28/29` + `op=41` (excluding `op=43/44`) and validate on a dense live Lot.

---

## 10. Empirical UI Layout & Input Findings (`cWinDesignFamily` / `cWinDesignCharacter`)

* **`cWinDesignFamily` (`800×600` Create-A-Family)**:
  * Up to 8 Sim portraits are arranged in a **4×2 grid** (top row `1–4`, bottom row `5–8`), not a 1D list — grouping Sim targets by `y` (`<= 35 px` row tolerance) sorted by `x` keeps D-Pad Left/Right horizontal within a row and Up/Down stepping between rows.
  * Family Name `TextInput` sits at `y < 100`, 3 right-column action buttons sit at `x >= 565` (topmost = `AddSim` at `y ≈ 155`), and `Done` (left) / `Cancel` (right) sit at `y >= 490`.
* **`cWinDesignCharacter` (`800×600` Create/Edit-A-Sim)**:
  * The 5 personality meters (`y: 140..320`, `x < 360`) have live guest X centers that differ from `260` (plus narrow `< 40 px` label/button widgets to their left). Clicking near actual widget bounds (`r.left + 4` / `r.right - 4`) is required to reach the full `0..10` range (fixed `±42 px` offsets cap at `8/10`).
  * The Bio `TextInput` (`360 <= y < 490`, `x ≈ 400`) has a larger horizontal offset from `PersonalityBar` (`x ≈ 260`) than `Done`/`Confirm` (`x ≈ 200, y ≈ 550`), so generic 2D cone scoring skips Bio unless explicit vertical routing is applied.
* **OSK Docking vs. Text Fields (`640×480` virtual)**:
  * The `600×234` OSK panel docks cleanly at bottom (`y = 236..470`) for top-half fields (`y < 100`, Family/Sim Name) and at top (`y = 10..244`) for bottom-half fields (Bio `y ≈ 445`), selected automatically via `cursor_y >= guest_h * 0.5`.

---

## 11. `cOptionsMgr` CLI Flags & In-Game Graphic/PiP Addresses (`Sims.exe` v1.9.1.0)

* **Command-Line Override (`0x4e69a6`)**: `cOptionsMgr::DoRecon` (`0x4e64a0`) loads `UserData*/Options.iff` (`Optn` chunk) first, then immediately invokes `cOptionsMgr::ParseCommandLine` (`0x4e652e -> 0x4e69a6`), which accepts:
  * `-shadows on|off`, `-lighting on|off`, `-transui on|off`, `-terrdtl low|med|high`, `-chardtl low|med|high`, `-livepip on|off`
* **Verified Guest Memory Locations** (used by `crates/native-host/src/gfx_options.rs` to sync in-game changes back to `sims.cfg` on clean exit):
  * Shadows (`u8`): `0x006f0138` (`0` = off, `1` = on)
  * Lighting (`u8`): `0x006f013a` (`0` = off, `1` = on)
  * `cOptionsMgr` static singleton (`0x4e609e`): `0x006f25d8` (`+0x1` = `transui` `u8`, `+0x4` = `livepip` `u8`)
  * Character Detail (`u32`): `0x006d6360` (`0` = low, `1` = med, `2` = high)
  * Terrain Detail (`u32`): `[[[0x006e486c] + 0x20] + 0x18] + 0xcc` (`0` = low, `1` = med, `2` = high; via `0x4e6141 -> 0x4c4472 -> 0x49c484`)

---

## 12. Options Panel (`cWinOptions`) & Slider Auto-Mouse Findings (`Sims.exe` v1.9.1.0)

* **Verified Vtables & Offsets (`cWinOptions` / `cWinTriRadio` / `cTSWinSlider`)**:
  * `cWinOptions` (`0x0066_c428`, created by `cWinCPanel` `0x0066_ad44` under `gWinMgr + 0x2c` root window):
    * `+0xdc` (`u32`): `page_id` (`0` = Main Options, `1..=3` = subpages Graphic / Sound / Play; `cWinOptions::SetPage` at `0x517545`).
    * `+0xec`, `+0xf0`, `+0xf4` (`u32`): tab button pointers for subpages `1`, `2`, `3` (re-clicking the active tab button returns to `page_id = 0`).
    * `+0x188`, `+0x18c`, `+0x190` (`u32`): subpanel container pointers for subpages `1`, `2`, `3`.
  * `cWinTriRadio` (`0x0066_eee0`): 3-button container (Low / Med / High) holding 3 child `cTSWinBtn` (`0x0067_3e38`) widgets under `+0x38` — traverse through `cWinTriRadio` rather than treating the container itself as a target.
  * `cTSWinSlider` (`0x0067_58d4`): `+0xd4` (`u32` orientation, `1` = horizontal), `+0xd8` (`i32` min), `+0xdc` (`i32` max), `+0xe0` (`i32` cur), `+0xe4`/`+0xec` (track start/end), `+0x11c` (`u8` enabled). `OnMouseDown` (`0x5f5fea`) maps click `(x, y)` directly to `SetValue`, so synthetic clicks adjust values without dragging.
* **Auto-Mouse Pitfalls & Design Rules (`dialog_nav.rs` / `input.rs`)**:
  1. **Wait for Subpanel Animation & Focus Inside Subpanel**: When entering a subpage (`page_id = 1..=3`), `cWinOptions + 0xdc` updates before the subpanel animates in and exposes visible children, while main-panel buttons (`Save` at top-left) remain visible. Wait until the active subpanel container has `>= 1` visible interactive child before switching `page_key`, and set `is_initial = true` on the first child inside the subpanel (never `Save`).
  2. **Keep `page_key` Independent of Dynamic Widget Lists**: Never hash widget lists/positions into `page_key` for screens with dynamic toggles (e.g., `Shadows` checkbox) or live sliders; key strictly on `(options_ptr, effective_page_id)` so toggling options never re-snaps the cursor back to the initial button.
  3. **Preserve Vertical Alignment on Stacked Sliders**: Keep `Slider` `NavTarget.x = rect.center().0` (never live thumb `cur_val` X) so D-Pad Up/Down steps cleanly between stacked rows (`SFX` -> `Music` -> `Voices`) without skipping misaligned rows, while Right Analog Stick reads `cur_val` (`+0xe0`) to compute synthetic click X without displacing the cursor.
  4. **Restore Tab Focus on Back**: When `Cancel` (`B`) exits a subpage back to `page_id = 0`, restore focus to the subpage's tab button position rather than resetting to `Save`.
