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

## 6. Phase 3 Performance Profiling & ARM64 Optimization Measurements (Verified 2026-12-03)

* **Physical R36H 20s Neighborhood 1 Profile (`warmboot_v1.snap` restore in `0.99s`)**:
  * **Idle Neighborhood Frame Cap**: Idle Neighborhood 1 is self-paced by `Sims.exe` at ~5 FPS (`98–100` frames / `3,308` `Surface_Blt` calls per 20s), so CPU savings manifest as additional idle/wait headroom in Neighborhood and directly boost FPS during active Lot gameplay & camera panning.
  * **`D3DDevice_DrawIndexedPrimitive`**: Improved from `2,042.6 ms` (`1.590 ms/call`, 1,285 calls) → **`1,187.1 ms`** (**`0.913 ms/call`**, 1,300 calls) — **`1.74×` faster (`-42.6%`)** via RGB565/555/4444 LUTs, integer `combine()`, incremental edge stepping, 16-bit Z-compare, zero-alloc frustum fast-path, and per-draw `DrawTransform` (`view_proj` + `normal_cofactors`).
  * **`Surface_Blt` (16-bit source color-key)**: Accelerated with ARM64 NEON 8-pixel `vld1q_u8`/`vceqq_u16`/`vbslq_u16`/`vst1q_u8` (`0.108 → 0.100 ms/call`).
  * **Guest `env.nativeKernel` + Compiler Register Promotion (`M3.2–M3.5`)**:
    * `BLOCK_INTERVAL_NATIVE = 32768` + loop-header-only checkpoints + no `TRAP_VA` store + `promote_native` (register caching across guest memory `load`/`store`s) reduced `.wasm` from `62.50 → 53.53 MiB` (`-14.4%`), `.cwasm` (`OptLevel::Speed`) from `113.46 → 92.02 MiB` (`-18.9%`), `env.blockTrace` polls **`8×`** (`29,580 → 3,758`), and steady RSS from `304.2 → 276.4 MiB` (`-27.8 MiB`).
    * Native host kernels in `crates/native-host/src/kernels.rs`: `0x499b54` (`op=1`, RGB565 full span + `alpha=0` fast-skip), `0x498830` (`op=2` full, `op=3` masked `trailing_zeros`), `0x469792` (`op=5`), and `0x4697dd` (`op=6`, ~12–16% in-lot dirty-rect AABB scan).
    * Lock-free inline fast-paths in `crates/native-host/src/scheduler.rs` for 8 `user32.dll` Rect APIs (`474k+` in-lot calls), `SLICE_MS = 8`, and `DDLOCK_READONLY` zero-copy unlock in `surface.rs`.
  * **Verified Live In-Lot Gameplay Results on Physical R36H (after M3.5)**:
    * Buy/Build/Option Mode (idle): **`12–16 FPS`** | Pause in Lot: **`10–12 FPS`** | Live Mode (Play): **`4–8 FPS`** (up from `2 FPS`) | Camera Pan in Buy Mode: **`2 FPS`**.
  * **M3.6 Empirical Results (Verified 2026-12-03 on Physical R36H)**:
    * **`640×480` Quick Resolution Experiment (`compile_guest --res 640x480`)**: Confirmed UI clips off-screen (`UIGraphics.far` is fixed at `800×600`) and FPS did **not** improve (bottlenecks are resolution-independent SimAntics/API/surface-copy overhead, not GPU fillrate). Reverted R36H back to native **`800×600`**; kept dynamic framebuffer sizing in `input.rs` and optional `--res` flag in `compile_guest.rs`.
    * **Opt-in Lazy `Surface_Unlock` Readback (`kernel.set_lazy_unlock(true)` + `host_pixels_current`)**: Reduced `ddraw.dll!Surface_Unlock` from **`11,362.8 ms`** (`30,968` calls) → **`97.8 ms`** (`30,014` calls, **`116×` faster / `-99.1%`**), lifting in-lot Pause FPS from `10–12` → **`16–18 FPS`**. Default remains `false` so all `218 + 19` upstream `sims-runtime` tests pass untouched.
    * **Whole-Function ARM64 NEON Kernel `op = 7` (`0x498830`)**: Replaced the entire `0x498830` RGB565 alpha compositor (previously **`25.29%`** of warm-boot in-lot guest CPU across `0x498ab6`/`0x4988c6`/`0x4989dc`/`0x498ad6`/`0x49890f`/`0x498b2c`) with a single native host entry using ARM64 NEON 16-pixel `vmaxvq_u8` transparent-skip and `vminvq_u8` + `vst1q_u8`×2 32-byte opaque copy. Eliminated `0x498830` completely from Top 25 Hot Guest VAs (`0.00%`) with bit-exact rendering.
    * **Camera Pan Auto-Repeat (`input.rs`)**: Added 20 Hz (`50 ms`) `WM_KEYDOWN` (`repeat: true`) auto-repeat while Right Analog Stick is held, fixing single-step camera pan stoppage.
    * **M3.7 Empirical Results (Verified 2026-12-03 on Physical R36H, 1,085.39s / 18-min live gameplay profile)**:
      * **Zero-Copy Direct Guest-RAM Blit/D3D (`GuestMemory::{slice,slice_mut,slices_mut_pair}`)**: Eliminated `960 KiB` `Surface_Lock` ↔ `Surface_Blt`/`D3D` ping-pong when `lazy_unlock == true`:
        * `ddraw.dll!Surface_Lock`: `0.240 ms/call` → **`0.0061 ms/call`** (`5,375.5 ms` / `885,403` calls — **`39.5×` faster / `-97.5%`**).
        * `ddraw.dll!Surface_Unlock`: `0.0033 ms/call` → **`0.0017 ms/call`** (`1,549.5 ms` / `885,399` calls — **`1.9×` faster**).
        * `ddraw.dll!Surface_Blt`: `0.166 ms/call` → **`0.105 ms/call`** (`18,353.7 ms` / `175,256` calls — **`1.58×` faster / `-37%`**).
      * **Zero-Alloc D3D Scratch (`#[serde(skip)] DrawScratch`) & 16-bit RGB565 Span Rasterizer (`d3d/{mod,draw,clear,raster,texture}.rs`)**:
        * `ddraw.dll!D3DDevice_DrawIndexedPrimitive`: `0.834 ms/call` → **`0.682 ms/call`** (`9,607.2 ms` / `14,079` calls — **`1.22×` faster / `-18%`**), skipping 1.92 MiB `f32` depth writes/clears when native 16-bit depth is attached.
      * **Verified Live R36H Gameplay & Memory**: Pause in Lot (at mailbox) peaked at **`30 FPS`** (up from `16–18 FPS`), open-area camera pan **`4–8 FPS`** (up from `2 FPS`), furnished house pan **`2 FPS`**, auto-refresh `warmboot_v1.snap` after house save in **`2.11s`**, RSS **`405.4 MiB`** (`0 MB` swap). All `218 + 19` upstream `sims-runtime` tests pass untouched.
      * **Remaining Top Bottlenecks (M3.8 Targets — Native Runtime is now <3.1% of wall time; Guest CPU dominates house-pan)**:
        1. `0x005b8dc7`: **`17.74%`** (`20,372` samples — `0x5b8dba` string hash loop).
        2. `0x00606xxx` – `0x00609xxx` cluster (`0x606784`, `0x6066a6`, `0x60666f`, `0x609589`, `0x606501`, `0x6068cd`, `0x6067e7`, `0x6094eb`, `0x60ab03`, `0x609529`, `0x609342`): **`~26.3%`** combined guest CPU during furnished-house scrolling.
        3. `kernel32.dll!EnterCriticalSection` (`1,220,753` calls, `10,467.4 ms` exec / `4,597.8 ms` wait).
    * **M3.8 Empirical Results (Verified 2026-12-03 on Physical R36H, 113.94s focused house-panning profile)**:
      * **Mid-Function Native Kernels (`op = 8` RLE8 Blitter `0x606395` / `0x6064b8→0x6068ff`, `op = 9` 1bpp Bitmap Font `0x60a98a` / `0x60aad3→0x60ab6c`)**, **Whole-Function Inline Wasm `0x5b8dba` (`Op::I32_LOAD8_S`)**, and **Uncontended `EnterCriticalSection`/`LeaveCriticalSection` Fast-Path**:
        * `0x005b8dc7` (StringHash): `17.74%` → **`0.00%`** (eliminated from Top 25).
        * `0x00609xxx` + `0x0060ab03` (Bitmap Font): `~9%` → **`0.00%`** (eliminated from Top 25).
        * `kernel32.dll!EnterCriticalSection`: `1,220,753` calls → **`106` contended calls** (`99.99%` fast-pathed).
        * `0x00606xxx` (RLE8 Blitter): `~17%` → **`3.69%`** (`0x606501` `2.66%` + `0x6067e7` `1.03%` fallback edge cases).
      * **Verified Live R36H Gameplay**: Pause **`20–22 FPS`** (up from `16–18`), Buy **`16–18 FPS`** (up from `12–16`), Play **`2–12 FPS`** (up from `4–8`), furnished-house Panning **`2 FPS`**, RSS **`339.3 MiB`** (`0 MB` swap); regular-weight Thai Marquee and unconditional `VK_F1` on `Start` verified working. All `218 + 19` upstream `sims-runtime` tests pass untouched.
      * **Remaining Top Panning Bottlenecks (M3.9 Targets — Focused 113.94s House-Pan Profile)**:
        1. **Guest Software MP3 Decoder (`LBMPEG`: `0x62cxxx..0x631xxx` + `0x5f7cff`) + `_ftol` (`0x63604c`, `4.46%` calling `cpu_helper` 4× per float→int)**: **`~30–35%`** of Guest CPU (`0x63604c` `4.46%`, `0x62ccc1` `3.35%`, `0x62f82e` `2.92%`, `0x62c288` `2.87%`, `0x62ea6e` `2.84%`, `0x5f7cff` `2.65%`, `0x62f264` `1.42%`, `0x6311fe` `1.40%`, `0x62f217` `1.38%`, `0x6310b9` `1.31%`, `0x62e740` `1.16%`, `0x62f37d` `1.04%`).
        2. **Remaining RLE8 fallback (`0x606501` `2.66%` + `0x6067e7` `1.03%` = `3.69%`)** & **Isometric/Bucket long tail** (`0x580a92`/`0x580aa6` `1.95%`, `0x49fbdb` `1.59%`, `0x4b14de` `1.35%`, `0x49dbe0`/`0x49db12` `2.15%`, `0x49ef5f` `1.04%`).
    * **M3.9 Empirical Results (Verified 2026-12-03 on Physical R36H, focused house-panning profile)**:
      * **Inline Wasm Leaf Kernels (`crates/compiler/src/translate/kernels/fast_leaf.rs`)**:
        * `_ftol` (`0x63604c`, 39 B): Eliminated 4× `cpu_helper` host crossings per call via inline Wasm `i64.trunc_f64_s` (ARM64 `fcvtzs`) with NaN/Inf/range fallback guard.
        * `BucketScan` (`0x580a92`, 68 B): Eliminated `0x580aa6` (`1.95% → 0.00%`).
      * **Native Rust MP3 Offload (`op = 10` `0x62f56b` `CMpegLayer3::DecodeFrame` via `symphonia 0.6.1`, `op = 11` `0x5f7cc6→0x5f7d20` PCM De-interleaver)**:
        * **Bit-Reservoir Reset Invariant**: `cHitMp3DecoderDataSource` reuses a temporary frame buffer, so resetting `symphonia` on `expected_next_ptr != frame_start` reset every frame (`6460/6460`) and silenced MP3 audio. Resetting only on `[this+0x4a58] > 0` (`skip_samples` set by `CMpegBase::Open`) restored full BGM (Neighborhood/Radio/Buy/Build) with **`2,683` native frames (`2,603` non-zero, `0` fallbacks, `0` spurious resets)** and dropped `LBMPEG` (`0x62cxxx..0x631xxx` + `0x5f7cff`) from **`~30–35% → 0.00%`**.
      * **RLE8 `build_segments` Fallthrough Fix (`op = 8`)**: Bottom-up BMP block `0x60649d` merged `0x6064b8` as straight-line fallthrough and branched directly to `0x6064c2` / `0x606649`, bypassing `op = 8` (`ok=0`). Hooking `0x6064b8 | 0x6064c2 | 0x606649` achieved **`7,317` native hits, `0` fallbacks**, dropping `0x00606xxx` from **`15.38% → 0.00%`**.
      * **Native Rust `IsoFloorSpan` (`op = 12`, `0x49db98`) & `HashIterNext` (`op = 13`, `0x58757c` `hashtable_iterator::operator++`)**: Eliminated `0x49dbe0` (`0.00%`) and the `0x58757c`/`0x58759d`/`0x5875bb`/`0x4096c2`/`0x5b8dba` cache-GC cluster (**`15.21% → 0.00%`**).
      * **Verified Live R36H Gameplay & Memory**: Neighborhood **`30 FPS`**, Pause **`22–24 FPS`** (up from `20–22`), Buy/Build **`22 FPS`** (up from `16–18`), Play **`2–16 FPS`** (up from `2–12`), furnished-house Panning **`2–4 FPS`** (up from `2`), RSS **`336.7 MiB`** (`0 MB` swap), `SIMS_PROFILE="0"`. All `218 + 19` upstream `sims-runtime` tests pass untouched.
      * **Remaining Long-Tail Profile (Flat — No Single VA > 3.3%)**: Isometric sprite/wall blitter cluster (`0x49fbdb` `2.87%`, `0x49ef5f` `1.97%`, `0x49db12` `1.80%`, `0x49d957` `1.54%`, `0x49da9e` `1.51%`, `0x49f832` `1.39%` = `~11.1%`), `0x434ffd` (`3.01%`), `0x5824c8` (`2.46%`), `0x4ba845` (`2.27%`), `0x4b14de` (`2.19%`).
    * **M3.10–M3.11 Empirical Results (Verified 2026-12-04 on Physical R36H, 306.43s gameplay + 30s house-panning profile)**:
      * **Compiler Global Optimizations (`native_mode` opt-in)**:
        * **Intra-Segment Dead-Flag Elimination (`emit.rs`, `function.rs`)** + **Acyclic Leaf Checkpoint Elision** + **Pre-Checkpoint Whole-Function Kernels**: shrank `sims_guest.wasm` from `53.53 → 48.27 MiB` (**`-9.8%` / `-5.26 MiB`**), `sims_guest.aarch64.cwasm` from `92.02 → 89.77 MiB` (`-2.25 MiB`), `sims_guest.x86_64.cwasm` from `119 → 98.35 MiB` (`-17.3%`), and eliminated `_ftol` (`0x63604c`), `0x434ffd`, and `0x634c24` from Top 25 (`0.00%`).
      * **Runtime Host Fast-Paths (`raster.rs`, `transfer.rs`, `profiler.rs`)**:
        * In-place direction-aware `self_blit_slice` (`copy_within`) for `Surface_Blt` self-blit (`source_id == a[0]`): dropped `Surface_Blt` from `0.255 → 0.115 ms/call` (`2.2×` faster in mixed lot; `0.201 ms/call` during heavy 30s pan).
        * Zero-copy direct `process.slice_mut` in `ReadFile` + deferred `linked` lookup in `SetFilePointer`: dropped `ReadFile` to `0.0146 ms/call` (`0.5%` wall) and `SetFilePointer` to `0.0012 ms/call` (`0.2%` wall).
        * Added `tid=1` per-frame Wall-Time Breakdown in `BootProfiler`.
      * **M3.10–M3.11 Native & Inline Wasm Kernels (`kernels.rs`, `fast_leaf.rs`, `native-host/src/kernels.rs`)**:
        * `IsoWallCols` (`op=14`, `0x49da72`): **`355,810` hits, `0` fallbacks** (`0x49da9e` + `0x49db12` → `0.00%`).
        * `IsoMaskedSpan` (`op=15`, `0x49ef5f→0x49efb3`): **`110,966` hits, `0` fallbacks** (`0x49ef5f` → `0.00%`).
        * `IsoPalSpanClipped` (`0x49fbdb`), `IsoPalSpanUnclipped` (`0x49f832`), `Spr2PalSpan` (`0x4ba845`): inline Wasm tight loops → all `0.00%`.
        * `CacheGcSweep` (`op=16`, `0x5a0457→0x5a0479`): `done=3,535`, `yield=577,235` (`0x5a0457` + `0x5a38fd` `24.25%` → `0.00%`).
        * `IsoSpriteZBlit` (`op=17`, `0x4bbf78`, whole-function single-pass Z-tested sprite span): **`536,939` hits, `0` fallbacks** (`0x4bbfcc`/`0x4bc03a`/`0x4bc1d9`/`0x4bc241` `9.27%` → `0.00%`).
        * `Mp3Reinterleave` (`op=18`, `0x5f8ff7→0x5f904e`): **`10,687` hits** (`0x5f8ff7` `3.60%` → `0.00%`).
      * **Verified Live R36H Gameplay & Memory**: Neighborhood **`32–36 FPS`** (`12–36`), Pause **`34–36 FPS`** (up from `22–24`), Buy/Build **`34–37 FPS`** (up from `22`), Play **`10–26 FPS`** (up from `2–16`), Play+Pan **`0–4 FPS` (mostly `2`)**, RSS **`345.1 MiB`** (`0 MB` swap), `SIMS_PROFILE="0"`, `SIMS_LANG="Thai"`. All `218 + 19` upstream `sims-runtime` tests pass untouched.
      * **Root-Cause Breakdown for M3.12 (`tid=1` Wall-Time: `76.5%` Guest Wasm + `23.4%` Host API, Verified from `Sims.exe` Disassembly & `sims.log`)**:
        1. **`ddraw.dll!Surface_Blt` (`30,400 ms` / `150,951` calls = `0.201 ms/call`, `9.9%` wall)**: `present()` (`graphics/mod.rs:346-368`) pre-reserves an unused `1.92 MiB` `PendingFrame.pixels` (`mmap`/`munmap` churn `~10.7 GiB`/session) and clones `Rc<Vec<u8>>` (`strong_count == 2`), forcing every dirty-rect & `src_in_guest` primary blit during the `16 ms` pacing window to `Rc::make_mut` (`960 KiB` malloc+memcpy); `display.rs` also clones `960 KiB`/frame (`3.38s`). Fix in **M3.12a**: defer `1.92 MiB` alloc to `take_frame()`, clear `self.frame = None` after blit validation, double-buffer `FrameMailbox`, and add NEON fast-skip in `blit_16_src_key`.
        2. **`PacodeMat3x3` (`op=19`, `0x665540` = `4.66%` Guest CPU, currently `ok=0`)**: `0x665540` is a shared tail-jump label (`in_funcAddrs == false`), not `0x665413`. Real callers are **`0x665290`** (at `0x6652bf`) and **`0x6652d8`** (at `0x66530c`, sets `ecx = 0x6f7770`). Fix in **M3.12a** + log fallback counter for `disjoint()`.
        3. **`CacheGcSweep` (`op=16`, `yield=577,235`)**: `0x5979d5..0x597a0a` is a 15-insn pure read-only predicate (`[ecx]==1 && byte[ecx+0x7c]==0 && [ecx+0x78]!=0 && (([ecx+0x70]-[ecx+0x6c])&0xfffffffc)==0 && [ecx+0x78].wrapping_add([0x6d1a4c]) < deadline_u32`) whose 577k host↔guest yields hide inside `Guest Wasm + dispatch`. Inline in **M3.12a**.
        4. **M3.12b Inline Wasm Leaves (`fast_leaf.rs`, `16.61%` combined)**: `0x5da3c9` (`6.87%`, 5-insn `u32` scan), `0x4796d9`/`0x479718` (`2.96%`) + `0x48d490` (`2.56%`, rotated tile lookup calling `0x434ffd`), `0x5824c8` (`1.76%`, `hashtable::clear` skip-nulls), `0x4e98a2` (`1.32%`, 49-byte `stride=0x44` scan), `0x49da48` (`1.14%`, 80-byte binary search). *(Skip `0x5db10b` `5.65%` — polymorphic UI virtual-call scan.)*
        5. **M3.12b Host Kernels + NEON (`native-host/src/kernels.rs`, `14.16%` combined)**: `0x4c4bbf` (`3.21%`, masked Z-buffered RGB565 span, NEON 16-px `0xff` skip), `0x4b14de` (`3.15%`, isometric shadow darkening calling pure LUTs `0x438f9b` + `0x438f12` per pixel), `0x5fbf78` + `0x5fc013` (`4.17%`, EA XA ADPCM decoder, yield only on refill `0x5fc3af`), `0x5c7515` (`1.90%`, x87 3D vertex AABB), `0x49d957` (`1.73%`, wall/floor UV span).
        6. **M3.13 / Diminishing Returns**: `D3DDevice_DrawIndexedPrimitive` (`23,768 ms`, `7.8%` wall) can be specialized in `d3d/raster.rs` (skip GLES2 hardware D3D due to 16-bit Z-buffer sync cost on Mali-G31); File I/O (`0.7%`), `Surface_Lock` (`0.3%`), `HeapAlloc` (`0.46%`), and `service_host_locked` (`1.3%`) are no longer bottlenecks.
    * **M3.12a–M3.12b Empirical Results (Verified 2026-12-04 on Physical R36H)**:
      * **M3.12a**: Deferred `PendingFrame.pixels` `1.92 MiB` alloc to `take_frame()`, cleared `self.frame = None` before primary `Surface_Blt` mutation, double-buffered `FrameMailbox`, added NEON fast-skip in `blit_16_src_key`, fixed `op=19` (`PacodeMat3x3` hooked at `0x665290`/`0x6652d8` + removed interleaved `disjoint(dst, src)` false-reject), and inlined `0x5979d5` predicate in `op=16` (`CacheGcSweep`). Live R36H FPS: Neighborhood **`36–46`**, Buy **`20–42`**, Pause **`30–32`**, Play **`16–28`**, Pause+Pan **`2–4`**, Play+Pan **`0–2–4`**.
      * **M3.12b**: Added 6 inline Wasm leaf kernels (`fast_leaf.rs`: `0x5da3c9`, `0x4796d9`, `0x48d490`, `0x5824c8`, `0x4e98a2`, `0x49da48`) and 6 native/NEON host kernels (`op=20..=25`: `0x4c4bbf`, `0x4b14de`, `0x5fbf78`, `0x5fc013`, `0x5c74c0`, `0x49d957`). All 8 `sims-native-host` unit tests (including ARM64 NEON paths) passed natively on physical R36H `aarch64` + `218 + 19` upstream `sims-runtime` tests passed untouched.
      * **Verified Live R36H FPS (M3.12b)**: Neighborhood **`36–52–60`**, Buy **`38–40–40`**, Pause **`34`**, Play **`18–22–30`**, Pause+Pan **`2–4`**, Play+Pan **`0–2–2`** (camera rotation, shadows, and audio verified bit-exact).
    * **M3.12c Empirical Results (Verified 2026-12-04 on Physical R36H)**:
      * **Isolated 93.8s `Pause+Pan` Profile Findings**: `tid=1` wall time was **`89.5%` Guest Wasm + dispatch** (`111.5 ms/frame`) vs **`10.5%` Host API** (`13.0 ms/frame`). Exposed four hot targets: `IsoShadowSpan` (`op=21`, `ok=0, fallback=4,558,804` per-pixel host crossings + `0x4b14de` `3.90%`), `Entry32VecFind` (`0x5c10b4`: `0x4317d5`/`0x5c10f4`/`0x5c163f`/`0x636310` = `26.87%`), `TrieStringMatch` (`0x4728e9`: 6 blocks = `14.55%`), and `HashIterNext2` (`0x41ddb4`: `0x41ddda` = `1.65%`).
      * **Fixes**: Moved `IsoShadowSpan` (`op=21`) hook to pre-loop `0x4b14c7` (once per row) + added `SHADOW_FB_MASK` guard diagnostics; added zero-alloc native host kernels `Entry32VecFind` (`op=26`, `0x5c10f4→0x5c110a`) and `TrieStringMatch` (`op=27`, hooking both `0x472945 | 0x472947→0x472aa3` to avoid `build_segments()` fallthrough bypass); added inline Wasm leaf `HashIterNext2` (`0x41ddb4`). All `218 + 19` upstream `sims-runtime` tests and `10/10` `sims-native-host` unit tests (including ARM64 NEON directly on R36H) passed; `objdump` confirmed all emissions in `sims_guest.aarch64.cwasm` (`89.83 MiB`).
      * **Verified Live R36H FPS (M3.12c)**: Neighborhood **`36–52–60`** (`51.2–57.9` steady, RSS **`315.8 MiB`**, `warmboot_v1.snap` `137 MiB`), Buy **`38–40–42`**, Pause **`32–36`**, Play **`18–22–30`**, Pause+Pan **`2–4`** (more `4 FPS`), Play+Pan **`2–2–4`** (up from `0–2–2`), zero visual/shadow glitches.
    * **M3.12d + M3.13 Build, Deploy & Verification (2026-12-05 — Deployed on Physical R36H)**:
      * **Extended 331.76s R36H Panning Profile (`m312d_pan.log`)**: Confirmed 100% of M3.12c kernels hit with `0` fallbacks (`IsoShadowSpan op=21: ok=175,924, fallback=0, mask=0x0`; `Entry32VecFind op=26: ok=4,514`; `TrieStringMatch op=27: ok=2,658,596`). `tid=1` wall time was `92.4%` Guest Wasm+dispatch (`306.66s`, `~8.0M` kernel crossings) vs `7.6%` Host API (`25.09s`), with a flat profile (no VA > `3.43%`) led by the `0x49xxxx`–`0x4cxxxx` isometric cluster (~19%).
      * **M3.12d (`a38527f`)**: Added 12 isometric/CRT inline Wasm & native host kernels (`IsoBoundsSearch`, `CrtFloor`, `IsoTileLightAvg`, `IsoTileFlagCheck`, `HashFind32`, `PtrArrayFind18`, `VecContainsU32`, atomic `Spr2RowSkip`, `IsoUvSpan` inline Wasm, `IsoWallCols` early-out, and whole-sprite `IsoSpriteZBlitWhole` `op=28/29`) plus `--profile-boot`-gated per-kernel timing.
      * **M3.13 (`9a808e1`)**: Added opt-in `native_mode` function/loop-wide register promotion (`promote_native_function`, including zero-bloat single-segment loop hoisting for 0-call loops). Verified via `4/4` `sims-compiler` tests, `218 + 19` `sims-runtime` tests, `12/12` x86_64 `sims-native-host` tests (including Wasmtime JIT semantic equivalence across loops, calls, traps, and branches), **`11/11` ARM64 `sims-native-host` unit tests executed directly on physical R36H RK3326 (`0.01s`)**, and 10-frame x86_64 headless boot (`>4.5M` API calls, 0 traps). Shrank `sims_guest.wasm` `48.28 → 48.18 MiB` (`-108 KiB`) and `sims_guest.aarch64.cwasm` `89.83 → 89.33 MiB` (`-524 KiB`, zero L1I bloat); `sims-r36h.aarch64` (`6.6M`, `GLIBC <= 2.34`, `0` Cranelift).
      * **Verified Live R36H FPS (M3.12d + M3.13)**: Neighborhood **`34–52–60`**, Play **`1–22–30–42`** *(min–lowSteady–highSteady–max; peak up from `30 → 42`)*, Pause **`38–42–44–44`** *(up from `32–36`)*, Buy **`40–42–44–44`** *(up from `38–40–42`)*, Buy+Pan **`2–4–6`**, Pause+Pan **`2–4–6`** *(up from `2–4`)*, Play+Pan **`0–2–4`**, zero visual/sprite/shadow glitches.
    * **M3.14 Panning Optimization Phases A–D (Verified 2026-12-08 on Physical R36H)**:
      * **Phase A + A-Fix**: `Pass0DrawSkip` (`op=30`, `0x4ad3ba→0x4ad59c`, skipping 100% of redundant `bitmask=0x8` Pass 0 traversals), `HouseViewerSmoothPan` (`op=31`, `0x4a8d7c→0x4a8d72`, 4-px aligned direct-delta `SIMS_PAN_MODE="smooth"|"classic"` eliminating `StopScrolling`/`InvalidateAll` thrashing), `SNAP_VERSION = 4` + `blocks_crc32` auto-invalidation, and Dual-Layer GPU Smooth Pan scaffolding (`SIMS_GPU_SMOOTH_PAN="0"` by default because The Sims 1's bottom-left curved HUD rises to `y≈370` while grass extends to `y=600` on the right, making a flat horizontal split tear).
      * **Phase B**: `16 KiB` L1D-resident direct-mapped `$idxOf` cache (`2048 × 8 B` at `0xa20000`) + 16 0-FFI Inline Wasm IAT Shims (`9 Rect` + `5 Interlocked*` + `2 CriticalSection` with guest RAM mirror).
      * **Phase C (`native_mode` Compiler Structural Pass)**: Interprocedural least fixed-point `PF` elision + `compute_segment_flag_liveness` + `cmp/test+jcc` fusion, module-defined exported 16 register globals, cold `ACTUAL_RETURN == -1` trap, structured nested Wasm `loop` lowering + `RESUME_NEXT == 0` fast-path + Rank-1 wrapper checkpoint elision. Shrank `sims_guest.wasm` **`48.18 → 42.17 MiB`**, `sims_guest.aarch64.cwasm` **`89.33 → 78.46 MiB`**, ARM64 `.text` **`74.62 → 63.87 MiB` (`-14.4%`)**, `CNT`/`ADDV` **`156,276 → 1,217` (`-99.22%`)**, and `BR` **`25,530 → 10,584` (`-58.5%`)**.
      * **Phase D**: 9 bit-exact D1 macro panning kernels (`op=32..=40`), persistent 4-band multi-core `D3DDevice_DrawIndexedPrimitive` worker pool (`crates/runtime/src/graphics/d3d/parallel.rs`, `'static Arc<PoolShared>` + RAII `DispatchGuard`, `wasm32`-safe), and `SIMS_PAN_LOD="auto"|"off"` (defers `CacheGcSweep` + skips ground shadows strictly when pan-to-pan frame time `> 50 ms`, restoring 100% fidelity via `ForceInvalidate` on pan stop).
      * **Verified Live R36H Hardware FPS & Profile (`SIMS_LANG="Thai"`, `SIMS_PAN_MODE="smooth"`, `SIMS_GPU_SMOOTH_PAN="0"`, `SIMS_PAN_LOD="auto"`)**: Neighborhood **`52–57`**, Play **`28.6–33.2–42.3`** (sustained 30+ FPS), Dense Pan **`2–6–8`** (`6.2–7.8–9.6` unprofiled in `sims.log`, `11.6–18.4` medium/open — **`~2.5–3×`** faster than pre-M3.14 `2.0–3.6` baseline), RSS **`303–343 MiB`**, zero tearing/bouncing/glitches. Live `--profile-boot` (`227` scroll frames) confirmed `Pass0DrawSkip` `227/227` (`100%`), `DynamicPanLOD` `67,816` shadow skips / `216` GC defers / `4` clean invalidates, `op=32..=40` `3.05M` hits (`~0%` fallback), and identified the remaining dense-pan floor (`~130–185 ms/f`) as `~19,500` micro-kernel Wasm→Rust FFI crossings/pan-frame (`~60–65 ms/f`: `Spr2DecodeRow` `4,265/f`, `IsoPosSetupAndProject` `3,445/f`, `IsoFloorLightLookup` `2,957/f`, `IsoFloorSpan` `2,531/f`, `IsoWallFlagsRot` `1,735/f`, `IsoWallCols` `1,624/f`) + outer tile/object loop traversal (`~90 ms/f`) + `D3D`/`Surface_Blt` (`~23 ms/f`).
      * **Deferred M3.15 Future Work & Rationale**: Pausing at M3.14 Phase D because normal Play (`30–42 FPS`) and Neighborhood (`52–57 FPS`) are already smooth and Dense Pan is `~2.5–3×` faster with zero tearing/glitches; next steps carry higher engineering risk and are deferred to M3.15: (1) **True Curved-HUD 60 FPS GPU Smooth Pan** (intercepting the clean World surface before the curved bottom-left HUD `y ≈ 370` composites over grass `y = 600`, avoiding the flat `y = 500` tear) for immediate visual 60 FPS without deep renderer surgery, and (2) **FFI Crossing Elimination + Outer-Loop Fusion** in `0x4ad6cc`/`0x4af05b` (inlining leaf kernels back to Wasm or lifting the outer loop) to push true CPU Pan to `12–20+ FPS`.

---

## 7. Build Toolchain Speedup (Verified 2026-12-05 on Linux Docker Host)

* **Wasmtime 51 `parallel-compilation` in `compile_guest` (`crates/native-host/Cargo.toml`, `src/bin/compile_guest.rs`)**:
  * Setting `wasmtime = { version = "51", default-features = false, ... }` with `jit = ["wasmtime/cranelift", "wasmtime/all-arch"]` inadvertently left `parallel-compilation` disabled (`rayon` absent from `Cargo.lock`), forcing 1-core Cranelift AOT across all `25,530` functions.
  * Adding `"wasmtime/parallel-compilation"` to the host-only `jit` feature and calling `config.parallel_compilation(true)` (thread count controllable via `RAYON_NUM_THREADS`, zero impact on `--no-default-features` R36H builds) cut ARM64 `.cwasm` AOT (`89.33 MiB`) to **`38.39s`** on 8 cores (**`46.47s`** total PE→WASM→AOT).
  * Verified **bit-exact** `SHA256` parity with 1-core AOT (`dbf7b528b305df1d9f569b4f04f985c9de6ef585f5dead2766b01d3b42a2a325`) and ARMv8.0-A Cortex-A35 safety in `.wasmtime.engine` (`has_lse=0`, `has_pauth=0`, `use_bti=0`).
* **Local Docker `lld` Linker (`docker/Dockerfile.aarch64`, `docker/build-aarch64.sh`)**:
  * Debian Bookworm's `lld` package installs only `/usr/bin/ld.lld`, causing `aarch64-linux-gnu-gcc -fuse-ld=lld` to fail (`collect2: fatal error: cannot find 'ld'`) until both `/usr/bin/aarch64-linux-gnu-ld.lld` and `/usr/aarch64-linux-gnu/bin/ld.lld` are symlinked to `/usr/bin/ld.lld`.
  * Configured `-C link-arg=-fuse-ld=lld` strictly via Docker `ENV` (`CARGO_TARGET_{AARCH64,X86_64}_UNKNOWN_LINUX_GNU_RUSTFLAGS`) rather than `.cargo/config.toml` so CI and Windows MSVC builds remain unaffected. Always reuse `sims1-r36h-aarch64-build:latest` on `sims1-cargo-cache` to avoid `RUSTFLAGS` cache invalidation.
  * Verified `build_cache/sims-r36h.aarch64`: **`6.5 MiB`** stripped, `ELF64 AArch64`, `.comment` = **`Linker: Debian LLD 14.0.6`**, `NEEDED = [libgcc_s.so.1, libm.so.6, libc.so.6]`, max `GLIBC_2.34`, `0` Cranelift symbols, incremental `main.rs` ThinLTO rebuild = **`68s`**.
* **Fast Host/Test Profile `[profile.release-fast]` & `build-aarch64.sh --fast` (Verified 2026-12-08 on Linux Docker Host)**:
  * Added `[profile.release-fast]` (`inherits = "release"`, `lto = false`, `codegen-units = 16`, isolated `target/release-fast/` cache) in `crates/native-host/Cargo.toml` plus `--fast` flag in `docker/build-aarch64.sh` (default remains `--release` `lto = "thin"` for R36H FPS benchmarks and GitHub releases).
  * **Verified Warm Incremental Timings**:
    * `cargo test --profile release-fast --features jit --bin sims-native-host`: compile **`26.37s`** (down from **`4m 03s`**, **~9.2×** faster) + `28/28` tests (`23.55s`) = `51s` total.
    * `cargo build --profile release-fast --features jit --bin compile_guest`: **`3.42s`** (down from **`4–7 min`**); output `.cwasm` (`78.46 MiB`, `43.13s` AOT) matched `--release` **bit-exact** (`SHA256 22f457ef...`).
    * `./docker/build-aarch64.sh --fast`: **`45.69s`** (`6.7 MiB`, `Linker: Debian LLD 14.0.6`, `GLIBC <= 2.34`, `0` Cranelift) vs default `./docker/build-aarch64.sh` (`1m 40s`, `6.6 MiB`, confirmed zero dependency cache invalidation in `target/aarch64-unknown-linux-gnu/release/`).
