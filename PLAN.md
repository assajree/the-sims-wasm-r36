# PLAN.md — The Sims 1 Native ARM64 Port for R36H (Phased Blueprint)

This roadmap guides subsequent sessions working inside `/mnt/d/r36h/sims1` to bring **The Sims 1: Complete Collection (v1.9.1.0)** to **R36H / playOS** using **`Wasmtime AOT ARM64 (runtime-only)` + `crates/runtime` (Native Rust) + `crates/native-host` (SDL2/GLES2/ALSA/POSIX)**.

> **Phase 0 Status: COMPLETE** (`build_cache/sims_guest.wasm` + `build_cache/sims_guest.aarch64.cwasm` + `build_cache/sims_guest.json` verified and ready).
> **Phase 1 Status: COMPLETE** (Verified on x86_64 headless + physical R36H `playOS` Kernel `4.4.189`: `Mali-G31` KMSDRM GLES2 + `44100 Hz` ALSA audio + `GO-Super Gamepad` → Neighborhood 1 at **`320.6 MiB` RSS**, `0 MB` swap, baseline **`3.4 – 7.0 FPS`**, plus lossless `800×600` Makin' Magic splash auto-crop, warm-start snapshot `~4.5s`, and 60 FPS `.cur` cursor overlay).
> **Phase 2 Status: COMPLETE** (2.1 Full R36H `GO-Super Gamepad` controls with acceleration curve, camera pan, D-Pad camera panel, wall/mode/speed/floor/1:1 zoom shortcuts + 2.2 Native Thai `CP874` / `0x41e` / pure-Rust `rustybuzz` GDI `DrawTextA` verified live on physical R36H).

---

## Phase 1: Native Rust Host MVP (Boot → Neighborhood, `USEnglish`) — ✅ COMPLETE

**Goal:** Replace `web/` with `crates/native-host/` so the translated game boots cleanly in native Linux (first verified on WSL `x86_64` headless/PNG, then cross-compiled for `aarch64` on R36H with SDL2 KMSDRM + Audio).

### Core Constraints for Phase 1
* Language: **`USEnglish`** (`SIMS_LANGUAGE=USEnglish`, `SIMS_OTHERLANGUAGE` removed so `Sims.exe` does not force `UKEnglish`, `SIMS_GAME_EDITION=255`).
* Resolution: Native **`800×600`** from `UIGraphics/UIGraphics.far` — **filter out the loose `1920×1080` / `1920×100` BMP + `TallSubPanel.TGA` (`1920×150`) + `.bak` overrides** under `UIGraphics/*/`, while losslessly center-cropping `UIGraphics/Other/setup*.bmp` (`1920×1080` RLE8 → `800×600`) to preserve the Makin' Magic / Thai splash screens.
* Saves & Registry: **Strict read-only access** to `/mnt/d/Game/The Sims`; all writes go to `--save-dir` (isolated overlay for `save_journal.sms1` + `registry.json`).
* Startup args: Pass `-skip_intro -skip_verify -r800x600` to skip AVI DirectShow intro and CD check.

### Implementation Checklist
- [x] **1.1 Inspect `crates/runtime` Rust API vs `crates/runtime/src/browser.rs`**
  * Mapped every method directly to `sims_runtime::{Process, kernel::Kernel}` in `crates/native-host/src/{linker,scheduler}.rs` with zero JSON round-trips on the hot path.
- [x] **1.2 Implement `host_memory.rs` (`GuestMemory` over Wasmtime Linear Memory)**
  * Implemented `SharedGuestMemory` (`mmap` 4 GiB + 64 MiB `PROT_NONE` + page-granular `mprotect`) shared across all guest thread `Store`s via `wasmtime::MemoryCreator` / `LinearMemory`, verified on ARM64 Kernel `4.4.189`.
- [x] **1.3 Implement `files.rs` (Lazy POSIX VFS + Save Overlay + 1080p Filter + Splash Auto-Crop)**
  * Lazy `FileExt::read_exact_at` behind a 64-slot LRU `FdPool`, skips 17 loose 1080p overrides (`BMP`/`TGA`/`.bak`), auto-crops `UIGraphics/Other/setup.bmp` & `setupth.bmp` (`1920×1080` RLE8 → `800×600`), isolates writes in `--save-dir`.
- [x] **1.4 Implement `linker.rs` & Trampolines (Port of `web/runtime/linker.js` + `dispatch.js`)**
  * Maps `Sims.exe` + `gimex.dll` (`0x10000000`) + `ijl10.dll` (`0x10100000`) via `sims_compiler::Compiler::load_plan()`, patches IAT, wires `Table` trampolines & 16 register globals, generates compact `204 KiB` `sims_guest.meta.json`.
- [x] **1.5 Implement `scheduler.rs` (Native Thread/Wait Loop — No JSPI)**
  * Cooperative `TurnScheduler` over OS threads (`Mutex`/`Condvar`) handling `CreateThread`, `Sleep`, `WaitFor*`, `EnterCriticalSection`, `ExitThread`, re-entrant callbacks, WinMM timers, and SEH.
- [x] **1.6 Headless Verification on WSL `x86_64` (Fast Debug Loop)**
  * Booted AOT runtime-only (`sims_guest.x86_64.cwasm`) to Neighborhood 1 in `~56.8s` (`229.1 MiB` RSS, `audio_peak=0.4874`), visually verified `800×600` Makin' Magic splash + Neighborhood 1 PNG.
- [x] **1.7 Implement `display.rs` (SDL2 KMSDRM + GLES2) & `audio.rs` (SDL2/ALSA)**
  * Dynamic `dlopen("libSDL2-2.0.so.0")` + `SDL_GL_GetProcAddress`, direct `GL_RGB` + `GL_UNSIGNED_SHORT_5_6_5` GPU upload scaling `800×600 → 640×480` with `u_uv_rect` zoom uniform, `44100 Hz` stereo `f32` ALSA ring buffer, and `GO-Super Gamepad` input.
- [x] **1.8 Cross-Compile ARM64 (`aarch64-unknown-linux-gnu`) & R36H Boot Test**
  * Built `build_cache/sims-r36h.aarch64` (`5.1 MiB`, Wasmtime 51 runtime-only, 0 Cranelift, max `GLIBC_2.34`) via `docker/build-aarch64.sh`.
  * Verified live boot on physical R36H (`playOS` Kernel `4.4.189`, `Mali-G31` KMSDRM, `44100 Hz` ALSA, `GO-Super Gamepad`) to Neighborhood 1: **`320.6 MiB` RSS** (`0 MB` swap), baseline **`3.4 – 7.0 FPS`**.

**Phase 1 Definition of Done:**
1. Headless x86_64 captures valid `800×600` Neighborhood PNG without crash.
2. `sims-r36h.aarch64` boots on R36H via `sims_guest.aarch64.cwasm`, displays Neighborhood on `640×480` IPS screen with working audio, and records baseline FPS & RSS memory.

---

## Phase 2: Controls (Gamepad → Mouse + Zoom 1:1) & Native Thai (`CP874` + FreeType)

*(Prioritized early per user decision so Thai text legibility on the 3.5" 640×480 screen can be verified before performance tuning.)*

### 2.1 Gamepad-to-Mouse & Handheld UX (`crates/native-host/src/input.rs` + `display.rs`) — ✅ IMPLEMENTED
* [x] **Left Analog Stick (`a0/a1`)**: Virtual mouse cursor with non-linear acceleration curve (`0.25*t + 0.75*t²`, `0.7×` precision scale in 1:1 Zoom, tunable via `SIMS_CURSOR_SPEED`).
* [x] **Right Analog Stick (`a2/a3`)**: Camera pan (`Arrow Keys`: Up/Down/Left/Right).
* [x] **Face Buttons (`GO-Super Gamepad`: `b0`=B, `b1`=A, `b2`=X, `b3`=Y)**:
  * `OK` (`A` or `B`, auto-detected from `playfe.cfg` `swap_ab` / ArkOS `es_settings.cfg` / `Switch_AB`, override via `SIMS_SWAP_AB`) = Left Mouse Click (hold to drag walls/floors)
  * `Back` (opposite of `OK`) = Right Mouse Click / Cancel
  * `X` (`b2`) = Toggle Build Mode (`F3` ↔ `F1` Live)
  * `Y` (`b3`) = Toggle Buy Mode (`F2` ↔ `F1` Live)
* [x] **Shoulders, Sticks, D-Pad & Center**:
  * `D-Pad` (`b8..b11` + `SDL_JOYHATMOTION`) = Camera panel: Up/Down = Zoom (`+`/`-`), Left/Right = Rotate (`,`/`.`)
  * `L1` / `R1` (`b4` / `b5`) = Game Speed Down (`3→2→1→P`) / Up (`P→1→2→3`)
  * `L2` / `R2` (`b6` / `b7`) = Wall Mode Down (`End`) / Up (`Home`)
  * `L3` (`b14`) = Floor Up / Down toggle (`PageUp` / `PageDown`)
  * `R3` (`b15`) = Toggle **1:1 Pixel Zoom Magnifier** centered around cursor
  * `Select` (`b12`) = `Space` (switch Sim / rotate object)
  * `Start` (`b13`) = Toggle Play/Pause in Live Mode (`P` ↔ last speed `1/2/3`), or return to Live + Play (`F1` + last speed) from Buy/Build Mode; also skips Nostalgic Splash
  * `Select + Start` = Clean quit (with combo guard so single-button actions never misfire)

### 2.2 Native Thai Language Support (`SIMS_LANGUAGE=Thai`) — ✅ IMPLEMENTED (Headless Verified)
* [x] **Step 1 (`crates/runtime/src/kernel/text.rs` & `startup.rs`)**: Added complete `CP874` (TIS-620 / Windows-874) decode/encode tables for `MultiByteToWideChar` / `WideCharToMultiByte` + dynamic `GetACP`/`GetOEMCP`/`GetCPInfo`/`IsValidCodePage` (`874` & `1252`).
* [x] **Step 2 (`crates/runtime/src/kernel/locale.rs`, `mapping.rs`, `information.rs`)**: Added Thai locale `0x41e` support in `GetStringTypeA` (Thai Unicode `U+0E01..U+0E5B` CTYPE1 classification), `LCMapStringW`, `GetUserDefaultLCID`, and `GetLocaleInfoA/W` (`874` / `th` / `TH`).
* [x] **Step 3 (`crates/runtime/src/gdi/`, `user/text_measure.rs`, `crates/native-host/src/thai_font.rs`)**:
  * Split `Gdi::Context` `SelectObject` into per-type slots (bitmap/font/brush/pen), stored full `CreateFontA` `FontSpec`, added top-down/bottom-up + 1/4/8/16/24/32bpp `Bitmap::blit_text`, and exposed pluggable `TextRenderer` trait (zero new deps in `crates/runtime`).
  * Implemented pure-Rust `ThaiTextRenderer` (`rustybuzz` + `ab_glyph_rasterizer`) loading `NotoLoopedThai-Regular.ttf` / `Bold.ttf` with OpenType GSUB/GPOS Thai vowel/tone-mark shaping, cluster-safe `DT_WORDBREAK`, and tunable `--font-size-boost` / `SIMS_FONT_BOOST` in `sims.cfg`.
  * Verified headless `--lang Thai` boot on x86_64 (`setupth.bmp` 800×600 + crisp Thai loading strings + Neighborhood 1 @ `272 MiB` RSS) and cross-compiled `build_cache/sims-r36h.aarch64` (`6.2 MiB`, `GLIBC <= 2.34`, `0` Cranelift).

**Phase 2 Definition of Done:**
* Playable full household session on R36H using only gamepad (enter lot, move Sim, buy object, save, reload).
* `SIMS_LANGUAGE=Thai` renders Thai UI, pie menus, and popups cleanly without mojibake or clipped tone marks, verifiable both in full-screen `0.8×` mode and `1:1` Zoom mode.

---

## Phase 3: RK3326 Performance Optimization & ARM64 NEON Kernels — 🚧 IN PROGRESS (M3.1–M3.13 Verified; Pan 30–60 FPS Hybrid Roadmap Phase A→D Active)

* [x] Profile CPU hot functions on physical R36H (`--profile-boot` in Neighborhood 1 and live 162s Residential Lot gameplay).
* [x] *(Already done in Phase 1)* `.cwasm` compiled with `OptLevel::Speed` (`-O2`) + `generate_address_map(false)`; **do not** switch to `-Os`.
* [x] **M3.1 Native Rust Runtime Graphics (`crates/runtime/src/graphics/`)**:
  * `d3d/texture.rs`: Const RGB565/555/4444 LUTs, power-of-2 bitmask wrap, pure-integer `combine()`.
  * `d3d/raster.rs`, `d3d/draw.rs`, `d3d/vertices.rs`: `f32` incremental edge-stepping rasterizer, precomputed `inv_area` / `u*rhw` / `v*rhw`, 16-bit integer Z-compare, row-wise `Target::clear()`, zero-alloc frustum fast-path, precomputed `DrawTransform` (`view_proj` + `normal_cofactors`). Reduced `D3DDevice_DrawIndexedPrimitive` from `1.590 ms/call` → **`0.913 ms/call`** (**`1.74×` faster, `-42.6%`**).
  * `raster.rs`: ARM64 NEON 8-pixel color-keyed 16-bit blit (`vld1q_u8`/`vceqq_u16`/`vbslq_u16`/`vst1q_u8`).
* [x] **M3.2 Native Host Kernels (`env.nativeKernel`) & Checkpoint Tuning (`crates/compiler/` + `crates/native-host/src/kernels.rs`)**:
  * Opt-in `Compiler::with_native_kernels(true)` (default `false` preserves 100% upstream test compatibility) with `BLOCK_INTERVAL_NATIVE = 32768` (**`8×`** fewer `env.blockTrace` polls: `29,580 → 3,758`).
  * Bit-exact native host kernels for `0x499b54` (`op=1`, RGB565 full span + `alpha=0` fast-skip), `0x498830` (`op=2` full span, `op=3` masked span with `trailing_zeros()` bit-skipping), `0x469792` (`op=5`), and `0x4697dd` (`op=6`, ~12–16% in-lot dirty-rect AABB scan). Short `StringHash` (`0x5b8dba`) stays inline in register-promoted Wasm.
* [x] **M3.3 In-Lot Runtime Fast-Paths (`surface.rs`, `scheduler.rs`, `ports/sims.sh`)**:
  * `DDLOCK_READONLY` (`0x10`) zero-copy unlock in `surface.rs` (note: partial-row unlock was intentionally reverted because `Surface_Lock` returns the full-surface base pointer and callers/tests may write outside the locked sub-rect).
  * Lock-free inline fast-paths for 8 `user32.dll` Rect APIs (`OffsetRect`, `InflateRect`, `SetRect`, `SetRectEmpty`, `CopyRect`, `IntersectRect`, `IsRectEmpty`, `PtInRect` — `474k+` in-lot calls), `SLICE_MS = 8`, and `SIMS_PROFILE="1"` config toggle in `sims.sh`.
* [x] **M3.4 Compiler Register Promotion & Loop-Header Checkpoints (`optimize.rs`, `function.rs`, `scheduling.rs`)**:
  * Added `promote_native` (keeps CPU-register globals in Wasm locals / ARM64 registers across guest memory `load`/`store`s, publishing once at control/call barriers, `uses >= 2`), restricted `block_checkpoint` to function entry & loop headers only, and dropped per-block `TRAP_VA` writes in native AOT mode.
  * Reduced `.wasm` `62.50 → 53.53 MiB` (`-14.4%`), `.cwasm` `113.46 → 92.02 MiB` (`-18.9%`), and steady RSS `304.2 → 276.4 MiB` (`-27.8 MiB`).
  * **Verified Live R36H In-Lot FPS (after M3.1–M3.5)**: Buy/Build/Option idle **`12–16 FPS`**, Pause in Lot **`10–12 FPS`**, Live Mode (Play) **`4–8 FPS`** (up from `2 FPS`), Camera Pan in Buy Mode **`2 FPS`**.
* [x] **M3.6 `640×480` Experiment, Lazy `Surface_Unlock`, Whole-Function NEON `0x498830` & Continuous Camera Pan**:
  * Tested in-RAM `640×480` patch (`compile_guest --res 640x480` + dynamic width/height in `input.rs`/`main.rs`) on physical R36H → confirmed UI clips off-screen (`UIGraphics.far` is `800×600`) and FPS did not improve; reverted R36H to `800×600`.
  * Implemented opt-in **Lazy `Surface_Unlock` Readback** (`kernel.set_lazy_unlock(true)` + `host_pixels_current` in `crates/runtime/src/graphics/`): slashed `Surface_Unlock` from `11,362.8 ms` → **`97.8 ms`** (`116×` faster, `-99.1%`), lifting in-lot Pause FPS to **`16–18 FPS`**, while keeping all `218 + 19` upstream `sims-runtime` tests passing.
  * Implemented **Whole-Function ARM64 NEON Kernel `op = 7`** for `0x498830` (`crates/compiler/src/translate/kernels.rs` + `crates/native-host/src/kernels.rs`), using 16-pixel `vmaxvq_u8` transparent-skip and `vminvq_u8` + `vst1q_u8`×2 32-byte opaque copy → eliminated `0x498830` (`25.29%` of guest CPU) completely from Top 25 Hot Guest VAs (`0.00%`) with bit-exact rendering.
  * Fixed Right-Stick Camera Pan stopping after 1 step by adding 20 Hz (`50 ms`) `WM_KEYDOWN` (`repeat: true`) auto-repeat in `crates/native-host/src/input.rs`.
* [x] **M3.7 Runtime D3D Acceleration & Zero-Copy Guest-RAM Blit/D3D (`30.3 s` target)**:
  1. **`D3DDevice_DrawIndexedPrimitive` (`d3d/{mod,draw,clear,raster,texture}.rs`)**: Added `#[serde(skip)] DrawScratch` to reuse vertex/index/light/point `Vec` buffers across draws, eliminated per-draw `Surface` clone and unnecessary 1 KiB palette copy (8bpp-only), added pre-decoded `TexFmt` + `sample_nearest_fast` + division-free `div255` `combine()` fast-paths (`MODULATE`/`SELECTARG1`), analytic per-row x-span bracketing, incremental `f32` attribute stepping with constant-`rhw` affine fast-path, specialized 16-bit RGB565 + 16-bit native-depth inner loop, and skipped redundant 1.92 MiB `f32` depth buffer writes/clears when native 16-bit depth is attached.
  2. **Zero-Copy Direct Guest-RAM (`memory.rs`, `process.rs`, `host_memory.rs`, `graphics/raster.rs`, `d3d/draw.rs`)**: Added optional `GuestMemory::{slice,slice_mut,slices_mut_pair}` (implemented on `HostMemory`) so when `lazy_unlock == true`, `Surface_Blt`/`Surface_BltFast` (fill, host→guest, guest→guest, guest→host) and `with_d3d_target` (color + native depth) operate directly on `guest_pixels` without `960 KiB` `Surface_Lock` ↔ `Surface_Blt`/`D3D` ping-pong copies. All `218 + 19` upstream `sims-runtime` tests pass untouched.
* [x] **M3.8 Mid-Function RLE8/BitmapFont Kernels, Inline Wasm StringHash & Uncontended CriticalSection Fast-Path (Verified 2026-12-03 on Physical R36H)**:
  1. **Mid-Function Block-Jump Native Kernels (`kernels.rs`, `native-host/src/kernels.rs`)**: Added `Kernel::Rle8Blit` (`op = 8`, `0x606395` / `0x6064b8→0x6068ff`, span-clipped 64-bit run fills + L1 RGB565 palette cache) and `Kernel::BitmapFont` (`op = 9`, `0x60a98a` / `0x60aad3→0x60ab6c`, direct 1bpp row blit eliminating per-pixel `0x6094eb`/`0x609342`/`0x609589` calls: `~9% → 0.00%`).
  2. **Whole-Function Inline Wasm `0x5b8dba` (`hash.rs`, `opcodes.rs`)**: Replaced `0x5b8dc7` per-byte budget-draining span with inline `Op::I32_LOAD8_S` local loop (`17.74% → 0.00%`).
  3. **Bincode-Safe `EnterCriticalSection`/`LeaveCriticalSection` Fast-Path (`synchronization.rs`, `scheduler.rs`)**: Added `try_enter_critical_section_fast`/`try_leave_critical_section_fast` inline alongside `Interlocked*` (`1.22M → 106` contended calls). Lifted live R36H FPS to Pause **`20–22`**, Buy **`16–18`**, Play **`2–12`**, RSS **`339.3 MiB`** (`0 MB` swap).
* [x] **M3.9 `_ftol`, Native `symphonia` MP3 Offload, RLE8 Fallthrough Fix, `HashIterNext` & `IsoFloorSpan` (Verified 2026-12-03 on Physical R36H)**:
  1. **Inline Wasm Leaf Kernels (`fast_leaf.rs`)**: `_ftol` (`0x63604c`, cuts 4× `cpu_helper` host crossings per call) and `BucketScan` (`0x580a92`, `1.95% → 0.00%`).
  2. **Native Rust MP3 Offload (`op = 10` `0x62f56b` via `symphonia 0.6.1`, `op = 11` `0x5f7cc6→0x5f7d20`)**: Eliminated guest `LBMPEG` software MP3 decoder (`~30–35% → 0.00%`) with `2,683` native frames (`0` fallbacks) and full BGM/Radio audio verified on R36H.
  3. **RLE8 `build_segments` Fix (`op = 8`)**: Hooked `0x6064b8 | 0x6064c2 | 0x606649` (`7,317` native hits, `0` fallbacks; `15.38% → 0.00%`).
  4. **Native `IsoFloorSpan` (`op = 12`, `0x49db98`) & `HashIterNext` (`op = 13`, `0x58757c`, `15.21% → 0.00%`)**: Lifted live R36H FPS to Neighborhood **`30`**, Pause **`22–24`**, Buy/Build **`22`**, Play **`2–16`**, furnished-house Panning **`2–4`**, RSS **`336.7 MiB`** (`0 MB` swap), with flat long-tail profile (no VA > 3.3%). All `218 + 19` upstream `sims-runtime` tests pass untouched.
* [x] **M3.10–M3.11 Dead-Flag Elimination, Leaf Checkpoint Elision, In-Place Self-Blit, Zero-Copy `ReadFile`, & Isometric/Cache-GC Kernels `op=14..18` (Verified 2026-12-04 on Physical R36H)**:
  1. **Compiler (`emit.rs`, `function.rs`, `fast_leaf.rs`, `kernels.rs`)**: Added opt-in intra-segment dead-flag elimination + acyclic leaf checkpoint elision + pre-checkpoint whole-function kernels (`sims_guest.wasm` `53.53 → 48.27 MiB`, `.cwasm` `92.02 → 89.77 MiB`) and inline Wasm palette span loops (`0x49fbdb`, `0x49f832`, `0x4ba845` → `0.00%`).
  2. **Runtime & Profiler (`raster.rs`, `transfer.rs`, `profiler.rs`)**: In-place `self_blit_slice` (`copy_within`) for `Surface_Blt`, direct `process.slice_mut` zero-copy `ReadFile` + deferred `linked` lookup in `SetFilePointer`, and `tid=1` per-frame Wall-Time Breakdown.
  3. **Native Kernels `op=14..18` (`native-host/src/kernels.rs`)**: `IsoWallCols` (`op=14`, `355,810` hits, `0` fb), `IsoMaskedSpan` (`op=15`, `110,966` hits, `0` fb), `CacheGcSweep` (`op=16`, `24.25% → 0.00%`), `IsoSpriteZBlit` (`op=17`, `536,939` hits, `0` fb, `9.27% → 0.00%`), `Mp3Reinterleave` (`op=18`, `10,687` hits, `3.60% → 0.00%`).
  4. **Verified Live R36H FPS**: Neighborhood **`32–36`**, Pause **`34–36`**, Buy/Build **`34–37`**, Play **`10–26`**, Play+Pan **`0–4` (mostly `2`)**, RSS **`345.1 MiB`** (`0 MB` swap). All `218 + 19` upstream `sims-runtime` tests pass untouched.
* [x] **M3.12a Panning Quick Wins (Verified 2026-12-04 on Physical R36H)**:
  1. **`Surface_Blt` Copy-Storm + `PendingFrame.pixels` Churn (`crates/runtime/src/graphics/{mod,raster}.rs`, `display.rs`)**: Moved `try_reserve_exact(1.92 MiB)` out of `present()` into `take_frame()`; cleared `self.frame = None` in `raster.rs::blit()` after validation (`width > 0 && height > 0`) before `dest_mut.pixels_mut()` so `Rc::strong_count == 1`; double-buffered/recycled `FrameMailbox` `Vec<u8>`s; added NEON `vminvq_u16`/`vmaxvq_u16` fast-skip in `blit_16_src_key`.
  2. **Fix `op=19` (`PacodeMat3x3`, `4.66%` Guest CPU)**: Re-targeted `crates/compiler/src/translate/kernels.rs` from `0x665413` → **`0x665290` and `0x6652d8`** (actual `jmp 0x665540` callers), removed overly conservative `disjoint(dst, src)` guard for interleaved vertex buffers, and added `PACODE_MAT_FB` counter.
  3. **Inline `0x5979d5` Predicate in `op=16` (`CacheGcSweep`)**: Inlined the 15-insn read-only predicate (`cache_gc_should_evict`) with `within(obj, 0x7d, mem_len)` and unsigned wraparound comparison.
  4. **Verified Live R36H FPS (M3.12a)**: Neighborhood **`36–46`**, Buy **`20–42`**, Pause **`30–32`**, Play **`16–28`**, Pause+Pan **`2–4`**, Play+Pan **`0–2–4`**.
* [x] **M3.12b Panning & Live-Play Hot VAs (Verified 2026-12-04 on Physical R36H)**:
  1. **Inline Wasm Leaf (`fast_leaf.rs`, `16.61%` combined)**: `0x5da3c9` (`VecScanU32`), `0x4796d9`/`0x479718` (`RotTileQuad`) + `0x48d490` (`RotTileByte`), `0x5824c8` (`HashClearSkipNull`), `0x4e98a2` (`Stride68Scan`), `0x49da48` (`BinSearch40`). *(Skipped `0x5db10b`.)*
  2. **Host Kernels + NEON (`native-host/src/kernels.rs`, `op=20..=25`, `14.16%` combined)**: `0x4c4bbf` (`IsoZMaskSpan`, NEON 16-px `0xff` mask skip), `0x4b14de` (`IsoShadowSpan`, inline `0x438f9b` + `0x438f12` shadow LUT + NEON), `0x5fbf78` + `0x5fc013` (`EaXaDecodeMono`/`EaXaStepMono`), `0x5c74c0`/`0x5c7515` (`VertexAabb`, NEON `vld3q_f32` AABB), `0x49d957` (`IsoUvSpan`). All 8 native-host unit tests (including ARM64 NEON paths) verified directly on physical R36H `aarch64` + `218 + 19` upstream `sims-runtime` tests pass untouched.
  3. **Verified Live R36H FPS (M3.12b)**: Neighborhood **`36–52–60`**, Buy **`38–40–40`**, Pause **`34`**, Play **`18–22–30`**, Pause+Pan **`2–4`**, Play+Pan **`0–2–2`** (camera rotation, shadows, and audio verified bit-exact).
* [x] **M3.12c Pure `Pause+Pan` Profile & Targeted Panning Fix (Verified 2026-12-04 on Physical R36H)**:
  1. **Profile Diagnosis (`89.5%` Guest Wasm)**: Found `IsoShadowSpan (op=21)` `ok=0, fallback=4,558,804`, `Entry32VecFind` (`26.87%`), `TrieStringMatch` (`14.55%`), and `HashIterNext2` (`1.65%`).
  2. **Implementation (`kernels.rs`, `fast_leaf.rs`, `native-host/src/kernels.rs`)**: Moved `op=21` (`IsoShadowSpan`) hook to pre-loop `0x4b14c7` + added `SHADOW_FB_MASK`; added `op=26` (`Entry32VecFind`), `op=27` (`TrieStringMatch`, hooking `0x472945 | 0x472947` with zero-alloc stack), and inline Wasm `HashIterNext2` (`0x41ddb4`). Verified `218 + 19` `sims-runtime` tests + `10/10` `sims-native-host` ARM64 tests on R36H.
  3. **Verified Live R36H FPS (M3.12c)**: Neighborhood **`36–52–60`** (RSS `315.8 MiB`), Buy **`38–40–42`**, Pause **`32–36`**, Play **`18–22–30`**, Pause+Pan **`2–4`** (more `4 FPS`), Play+Pan **`2–2–4`**, zero visual glitches.
* [x] **M3.12d Isometric Inline Wasm, Whole-Sprite Z-Blit (`op=28/29`) & Per-Kernel Timing (`a38527f`)**:
  1. Confirmed 331.76s R36H Panning profile (`IsoShadowSpan op=21: ok=175,924, fb=0, mask=0x0`; flat Top 25 led by `0x49xxxx`–`0x4cxxxx` isometric cluster + `~8.0M` kernel crossings).
  2. Added 12 isometric/CRT kernels (`IsoBoundsSearch`, `CrtFloor`, `IsoTileLightAvg`, `IsoTileFlagCheck`, `HashFind32`, `PtrArrayFind18`, `VecContainsU32`, atomic `Spr2RowSkip`, `IsoUvSpan`, `IsoWallCols` early-out, `IsoSpriteZBlitWhole` `op=28/29`) + `--profile-boot` per-kernel timing.
* [x] **M3.13 Structural Gains — Loop/Function-Wide Register Promotion (Verified 2026-12-05 on Physical R36H)**:
  1. Implemented opt-in `promote_native_function` in `crates/compiler/src/translate/optimize.rs` (with zero-bloat single-segment 0-call loop hoisting), shrinking `.wasm` `48.28 → 48.18 MiB` and `.cwasm` `89.83 → 89.33 MiB` (`-524 KiB`).
  2. Verified `4/4` `sims-compiler`, `218 + 19` `sims-runtime`, `12/12` x86_64 `sims-native-host` (including Wasmtime JIT equivalence), **`11/11` ARM64 `sims-native-host` tests on physical R36H (`0.01s`)**, and 10-frame x86_64 headless boot.
  3. **Verified Live R36H FPS (M3.12d + M3.13)**: Neighborhood **`34–52–60`**, Play **`1–22–30–42`**, Pause **`38–42–44–44`**, Buy **`40–42–44–44`**, Buy+Pan **`2–4–6`**, Pause+Pan **`2–4–6`**, Play+Pan **`0–2–4`**.

### M3.14 Panning 30–60 FPS Hybrid Roadmap (Phase A → Phase D)

**Confirmed Architecture & Requirements (from Live Pan Profile `2.77 FPS / ~360 ms/f` & Design Sign-off):**
1. **Target**: Sustained smooth **30–60 FPS** feel even during **Play+Pan** on densely furnished lots.
2. **Hybrid Architecture**: Pair real Guest CPU speedups (target **15–30+ true CPU FPS**) with **60 FPS Dual-Layer GPU Smooth Pan** on Mali-G31 (slides only the isometric World viewport via `gpu_shift = target_cam - frame.cam`, keeps the bottom HUD locked motionless, uses subtle edge-reveal matte fading, and snaps back 100% immediately on stop or outside Lot).
3. **Right Stick Control (`SIMS_PAN_MODE`)**: Default to **`SIMS_PAN_MODE="smooth"`** (Analog Smooth Pan using frame-paced direct-delta `HouseViewer::SetScrollPos` with 4-px X alignment, zero `StopScrolling`/`InvalidateAll` thrashing, zero mouse-cursor hijack, and automatic fallback outside Lot); retain **`SIMS_PAN_MODE="classic"`** in `sims.cfg` to switch back to original arrow-key panning anytime.
4. **Visual Fidelity & Dynamic Pan LOD**: Prioritize lossless CPU optimizations in Phases A–C, and include **Dynamic Pan LOD** (`SIMS_PAN_LOD="auto"|"off"`) in Phase D (auto-engages strictly during Play+Pan frame-time spikes and restores 100% fidelity immediately on stop; user-disableable).
5. **Upstream Cleanliness**: All `crates/compiler` structural optimizations stay strictly gated behind opt-in `native_mode` (default `false`), keeping all upstream `sims-compiler` & `sims-runtime` tests untouched and green.

* [x] **Phase A — Engine Quick Wins + Analog Smooth Pan + Dual-Layer GPU Smooth Pan (`4.8–7.2 CPU FPS` furnished / `8.2–15.8 CPU FPS` open verified on R36H; A-Fix applied)**:
  * **A1. Pass 0 Side-Effect Audit & Skip (`op = 30`, `0x4ad0c7`: `0x4ad3ba → 0x4ad59c`)**:
    * Verified all 6 `0x4b466e` (bit 3 = dirty-rect update) callers in `Sims.exe` are outside `0x4ad6cc`/`0x540610`; zero inline `[DrawContext+0x58]` reads exist in `0x4ad0c7..0x4b038a`; pre-loop side-effects (`0x4ad126` dirty-rect clip, `0x4ad133` `0x4ad69b` flush, `0x4b038a` lock) and post-loop `0x4b048c` unlock remain intact.
    * Skip the redundant `0x4ad3ba..0x4ad595` tile/roof draw loop strictly when `opt_rect == NULL`, `(DrawContext.flags[0] & 0x7) == 0`, `DrawContext.flags[3] == 0`, and `0x6f0bcc == 0 && 0x6f0bd0 == 0` (with `--profile-boot` `skipped`/`passed` diagnostic counters and safety guard).
  * **A2. Analog Smooth Pan (`op = 31`, `0x4a8b45`: `0x4a8d7c → 0x4a8d72` + `SIMS_PAN_MODE="smooth"|"classic"`)**:
    * Hook `HouseViewer::Draw` at `0x4a8d7c` to publish live Lot heartbeat, `(cam_x, cam_y, zoom, rotation)`, and UI mode (`[[0x6f2a08]+0xb0]+0x8`: `2` = Live `hud_top=500`, Buy/Build/Options `hud_top=450`), keep `0x6e4870 = 1` continuously while Right Stick is held, feed clamped 4-px-aligned direct-deltas into `0x4a83dc` via `0x4a8d72`, detect Lot-edge clamping, and cleanly trigger `0x4b0542` (`StopScrolling`) on stick release.
    * Auto-fallback to classic arrow keys when outside a Lot (`lot_active == false`) or when `SIMS_PAN_MODE="classic"`. Wire `SIMS_PAN_MODE`, `SIMS_PAN_SPEED`, and `SIMS_GPU_SMOOTH_PAN` in `ports/sims/sims.cfg`, `ports/sims.sh`, and `crates/native-host`.
    * **A-Fix**: Removed `non_lot_publish_streak >= 2` false Lot-exit on multi-`Surface_Blt` slow Lot frames (`~160 ms+`) in `smooth_pan.rs` in favor of a `1800 ms` `HouseViewer::Draw` heartbeat timeout while preserving `host_owns_scroll` across modal/hitch timeouts so guest `GLOBAL_SCROLLING` always recovers cleanly on resume (verified by unit tests), and temporarily defaulted `SIMS_GPU_SMOOTH_PAN="0"` in `ports/sims.sh` & `ports/sims/sims.cfg` pending curved HUD separation.
  * **A3. Dual-Layer GPU Smooth Pan 60 FPS (`crates/native-host/src/display.rs`, temporarily off by default pending curved HUD mask)**:
    * Tag every `HostFrame` with `FrameCameraMeta` `(in_lot, cam_x, cam_y, zoom, rotation, hud_top_y)`.
    * In `SdlGlesDisplay::present`, when active in Lot with non-zero `gpu_shift = target_cam - frame.cam` (capped to `±64 px` X / `±48 px` Y), render **Layer 1** (World viewport `y = 0..hud_top_y`, shifted UVs clamped with half-texel inset `v_split - 0.5/gh` + subtle dark-slate edge-reveal fade) and **Layer 2** (Locked HUD `y = hud_top_y..600`, unshifted). Immediately snap to `(0, 0)` on stick release, zoom/rotate/camera-jump, or leaving Lot.
* [x] **Phase B — L1D-Resident `emit_idx_of` Cache + 0-FFI Inline Wasm Shims (Headless & Unit Verified; ready for Phase C)**:
  * **B1 (`dispatch.rs`, `translate/mod.rs`, `linker.rs`, `snapshot.rs`)**: Added opt-in (`native_mode`) `16 KiB` L1D-resident direct-mapped `$idxOf` cache (`2048 × 8 B` `(va_tag, table_idx)` slots at `0xa20000`, inside reserved host range `0xa00000..0xb00000`, adopted in `Process`) using `(va ^ (va >> 11)) & 2047` (avoids false collisions on the `58%` non-4-byte-aligned MSVC functions across `Sims.exe`, `gimex.dll`, `ijl10.dll`) and single `i64.load` (`ldr x2, [x0, w1, uxtw]`) fast-hit with binary-search miss populate. Bumped `SNAP_VERSION = 4`, added `blocks_crc32` snapshot validation for automatic invalidation across `.cwasm`/`blocks.bin` rebuilds, and cleared `IDX_CACHE_ADDR` on snapshot restore.
  * **B2 (`program/shims.rs`, `emit/calls.rs`, `program.rs`, `synchronization.rs`, `scheduling.rs`, `scheduler.rs`, `main.rs`)**: Added `ImportTarget::InlineFunc` (direct `Op::CALL` → ARM64 `bl`, `217` direct call sites across `Sims.exe` + `gimex.dll`) for 9 `user32.dll` Rect APIs (`OffsetRect`, `InflateRect`, `SetRect`, `SetRectEmpty`, `CopyRect`, `IntersectRect`, `UnionRect`, `IsRectEmpty`, `PtInRect`), 5 `kernel32.dll` Interlocked APIs (`InterlockedIncrement`, `InterlockedDecrement`, `InterlockedExchange`, `InterlockedExchangeAdd`, `InterlockedCompareExchange`), and 2 `kernel32.dll` CriticalSection APIs (`EnterCriticalSection`, `LeaveCriticalSection`) backed by opt-in `cs_mirror` (`[owner_tid, depth, waiters, 0x43534d31]` in guest RAM, strict null-guard `>= 0x10000` & `(owner==0 && depth==0 && waiters==0)` / `(owner==tid && depth!=0)` invariants, `sync_cs_from_guest`/`sync_cs_to_guest` snapshot coherence, and clean host fallback on contention/waiters/uninitialized).
  * **Verification**: `221 + 19` `sims-runtime` tests (including multi-waiter FIFO & `cancel_wait` self-heal) + `24/24` `sims-native-host` Wasmtime JIT & unit tests (including relocated DLL shims, modal-pause scroll recovery, and `blocks_crc32` snapshot invalidation) green; rebuilt `sims-aot-compiler.x86_64`, `sims_guest.wasm` (`48.18 MiB`), `sims_guest.aarch64.cwasm` (`89.33 MiB`, ARMv8.0-A safe), and `sims-r36h.aarch64` (`6.6 MiB`, `GLIBC <= 2.34`, `0` Cranelift); x86_64 headless cold boot to Neighborhood 1 + warm-start snapshot v4 capture & restore verified (`100.0%` non-black, `0` crashes/traps).
* [x] **Phase C — Compiler Structural Pass (`crates/compiler`, opt-in `native_mode`; Headless, Differential & ARM64 Build Verified)**:
  * **C1 (`emit_flags.rs`, `emit_flags/{arithmetic,narrow,shifts}.rs`, `emit.rs`, `emit/{alu,arithmetic,exchange,strings}.rs`, `program.rs`, `function.rs`)**:
    * Elided NEON Parity Flag (`pf_seq()` / `i32.popcnt`) in functions that never observe `PF` locally (`jp`/`jnp`/`setp`/`setnp`/`pushf`/`lahf`), never return `PF` to a `PF`-observing caller, and never pass `PF` into a callee/tail-target that reads `PF` on entry (tracked via exact PF-only joint least fixed-point + `address_taken` analysis) — slashing ARM64 `CNT`/`ADDV` stalls from **`156,276 → 1,217` (`-99.22%`)**.
    * Fixed `compute_segment_flag_liveness` (`Shl`/`Shr`/`Sar` non-zero imm kills arithmetic flags + 32-bit `CL` shift elision when dead + `preserve_af` guard for narrow logic/shift ops before `lahf`/`pushf` + flag preservation through `Fpu`/`Xlat`/`Pushad`/`Popad`) and added sound joint least-fixed-point interprocedural flag liveness (`ret_flags_live`, `reads_flags_on_entry`, `func_needs_pf`, `address_taken` indirect-target filtering, conservative fallback on iteration cap).
    * Added `cmp`/`test`/`sub`/`and`/`or`/`xor`/`inc`/`dec`/`add` + `jcc`/`setcc` fusion directly to native Wasm comparisons (`i32.eq`/`lt_s`/`lt_u`/etc.) whenever flags are provably dead after the consumer (width-exact across 8/16/32-bit operands).
  * **C2 (`program.rs`, `emit.rs`, `linker.rs`, `scheduler.rs`, `main.rs`)**:
    * Converted all 16 register globals (`eax..teb_base`) in `native_mode` to module-defined mutable inline `VMContext` globals + exports (1 single `ldr`/`str` instead of 2 dependent loads), with `resolve_register_globals()` in `native-host` transparently supporting legacy imported-global `.cwasm` fallback.
    * Moved the `ACTUAL_RETURN == -1` trap into the cold branch of `if (ACTUAL_RETURN != fake_ret || ESP > ENTRY_SP)` on every `Call`.
  * **C3 (`flow.rs`, `function.rs`, `program.rs`)**:
    * Added recursive properly-nested structured Wasm `loop` lowering (`build_loop_regions` + `StructuredFlow` with explicit open-label stack) eliminating indirect `br xN` from loop backedges while preserving 100% mid-loop `RESUME_NEXT` warm-start semantics via cold `if (NEXT != 0)` dispatchers (linear `cmp+br_if` for `<= 6` children, single `br_table` for larger regions, `$keep_next` double `br_table` for `> 4` multi-segment loops).
    * Added `RESUME_NEXT == 0` straight-through entry fast-path (no store when already 0, zero `br_table` on normal call entry, ultra-slim 1-segment acyclic fast-path without `$exit`/`$top`/`br_table` or unused `ENTRY_SP`), fixed `loop_headers` false-positives on lower-VA `CALL` targets, and added cycle-free Rank-1 Acyclic Wrapper Checkpoint Elision (`<= 32` insns, `<= 4` segs, DAG depth `<= 2`).
  * **ARM64 Machine-Code Impact (`sims_guest.aarch64.cwasm`, Phase B → Phase C)**:
    * `sims_guest.wasm`: `48.18 MiB → 42.17 MiB` (`-6.01 MiB`, `-12.5%`); `sims_guest.aarch64.cwasm`: `89.33 MiB → 78.46 MiB` (`-10.87 MiB`, `-12.2%`); ARM64 `.text`: **`74.62 MiB → 63.87 MiB` (`-10.75 MiB`, `-14.4%`)**.
    * `CNT`: **`156,276 → 1,217`** (`-99.22%`); `ADDV`: **`156,276 → 1,217`** (`-99.22%`); `BR`: **`25,530 → 10,584`** (`-58.5%` static, all moved behind cold `cbnz` resume/dispatch paths).
    * `guest_004750a6`: **`820 B → 484 B`** (`-41.0%`); `guest_004ba5c5`: **`8,356 B → 7,232 B`** (`-13.5%`).
  * **Verification**: `28/28` `sims-native-host` tests (including Wasmtime differential tests comparing `native_mode = false` vs `true` across C1/C2/C3 + adversarial suite: caller→callee/tail-jump/transitive/indirect `PF` entry reads, 10-hop deep call-chain convergence, narrow `shl`/`test` `AF` preservation into `lahf`, memory-dest `sub+setl` & `stc; dec; jb` CF preservation, exported globals, `ACTUAL_RETURN == -1` trap & non-local unwind, 2-level nested loops + `> 6` items / `5` multi-segment loops `$keep_next` dispatcher with every `RESUME_NEXT` mid-loop ID, irreducible loops, `entry_id != 0`, and Rank-1 wrapper elision) + `220 + 19` `sims-runtime` tests + non-Node `sims-compiler` tests green; `0` clippy warnings in Phase C files; rebuilt `sims-aot-compiler.x86_64`, `sims_guest.{wasm,meta.json,blocks.bin,aarch64.cwasm,x86_64.cwasm}`, and `sims-r36h.aarch64` (`6.6 MiB`, `GLIBC <= 2.34`, `0` Cranelift); x86_64 headless cold boot to Neighborhood 1 (`non_black=100.0%`, `4,679` frames, `RSS=268.7 MiB`, `0` traps) + warm-start Snapshot v4 restore (`543 ms`) + 10 live frames (`1.13 s`, `non_black=100.0%`) verified.
* [x] **Phase D — Macro Native Lifting + Multi-Core D3D + Dynamic Pan LOD (Headless, Differential, `wasm32`, ARM64 Build & Live R36H Hardware Verified)**:
  * **D1 — Macro Native Lifting (`crates/compiler/src/translate/kernels.rs` + `crates/native-host/src/kernels.rs`, opt-in `native_mode`, FNV-1a verified, `op = 32..=40`)**:
    * Lifted **9 verified, self-contained hot panning kernels** with atomic bounds/aliasing checks, zero-mutation guest Wasm fallbacks, and `--profile-boot` diagnostics:
      * `op = 32` `Spr2DecodeRow` (`0x4ba5c5`, len `342`, `0x767bc13b1378d87f`): SPR2 RLE row decoder (`cmd 1/2/3/4/5/9` + `0x05 0xff` skip) with two-pass dry-scan bounds/aliasing verification.
      * `op = 33` `IsoWallFlagsRot` (`0x4aef32`, len `159`, `0x862f34e041847eb5`): tile wall-flag lookup + `0x434ffd`/`0x4aefd1`/`0x4aeea6` coordinate & 4-byte vector rotation (eliminates SEH + 3 calls).
      * `op = 34` `IsoProjectScreenYZ` (`0x4c9e4d`, len `333`, `0xcac81e1682bc5b42`): screen-Y & Z-table lookup + altitude interpolation (eliminates `OffsetRect`, `0x434e9b`, `floor`, 3× `_ftol`).
      * `op = 35` `IsoTileToScreen` (`0x4a9e60`, len `375`, `0x02149804731240ca`): tile world-to-screen projection with terrain altitude (eliminates SEH, `0x4796d9`, `0x4b3e97`, and global zoom save/restore).
      * `op = 36` `IsoSubtileToScreen` (`0x4a9fd7`, len `482`, `0xce0cb91c785694af`): subtile barycentric world-to-screen projection including exact `fx < fy` (`idiv -16`) slope math.
      * `op = 37` `Aabb8CornerProject` (`0x59a1ce`: `0x59a2f5 → 0x59a3a4`, len `608`, `0xb81ea063f8bd511a`): fuses 8-corner AABB expansion + 4 PACODE setters + `0x5a8130(6, 8)` (`0x665290` 3×3 transform) + `0x5c74c0` (`VertexAabb`) into 1 native call.
      * `op = 38` `IsoProjectToDrawCtx` (`0x4b99c2`, len `423`, `0x28e814bd858bab7f`): full isometric DrawContext projection with exact `0x4b462b` (`IsFlagClear`) polarity and runtime `[vtable+0] == 0x4a9fd7` guard.
      * `op = 39` `IsoPosSetupAndProject` (`0x4b97eb`, len `88`, `0x85433a65eb47df71`): world-pos setup + inline `0x478f70` bilinear terrain height + `0x4b99c2` chain with save/restore rollback on fallback.
      * `op = 40` `IsoFloorLightLookup` (`0x46755a`, len `526`, `0xdf9626d6e74c200a`): normal-tile (`tile_type != 0xfffb`) light lookup pushing bit-exact `f64` onto x87 `st(0)`, falling back cleanly for `0xfffb` special tiles.
    * *(Audited `0x4af0cb` inside the 4,876-byte `0x4af05b`: only ~15 instructions calling `0x434ffd`, already fused by `Kernel::Geometry` + Phase C — intentionally kept inline in Wasm to avoid net-negative FFI crossing overhead.)*
  * **D2 — Multi-Core `D3DDevice_DrawIndexedPrimitive` (`crates/runtime/src/graphics/d3d/{mod,draw,raster,parallel}.rs`)**:
    * Extracted `PreparedTri` + `BandTarget` (`y_offset`) and added persistent horizontal-band worker pool (`OnceLock<RasterPool>`, up to `3` persistent worker threads + main thread = `4` disjoint scanline bands on `>= 4`-core hosts, `#[cfg(not(target_arch = "wasm32"))]`, zero per-draw thread spawns, `'static` `Arc<PoolShared>` synchronization + RAII `DispatchGuard` preventing stack use-after-free on idle/last workers or panics, `split_at_mut` disjoint slices, exact `row_e0..2` scanline stepping from `tri.top` for 100% bit-exact parity, splits active `[min_y, max_y]` span when `tris >= 8 || area >= 4096`).
  * **D3 — Dynamic Pan LOD (`SIMS_PAN_LOD="auto"|"off"`, `smooth_pan.rs`, `kernels.rs`, `main.rs`, `ports/sims/sims.cfg`, `ports/sims.sh`)**:
    * Added `--pan-lod auto|off` (default `auto`) wired to `SIMS_PAN_LOD="auto"` in `sims.cfg`/`sims.sh` with lock-free `AtomicBool` hot-path flag and pan-to-pan hysteresis (`lod_was_panning` guard prevents false frame-0 activation after idle/pause; `> 50 ms` for 2 consecutive Lot pan frames or `>= 85 ms` single hitch to enter; `< 34 ms` for 4 consecutive frames or immediate pan stop to exit).
    * While active, defers `CacheGcSweep` (`op = 16`) and skips transient ground shadow darkening spans (`IsoShadowSpan` `op = 21`) without touching walls/floors/objects or Z-buffer; on pan stop (or LOD exit), triggers `HouseViewer::StopScrolling` / `ForceInvalidate` (`0x4b0542 -> InvalidateAll()`) so 100% of ground shadows restore cleanly on the very next frame, with full `--profile-boot` diagnostics.
  * **Verification**: `223 passed (+ 2 ignored) + 19 integration` `sims-runtime` tests (including bit-exact 2/3/4-band multi-core D3D tests across RGB565+16-bit native depth, 32bpp alpha-blend/alpha-test, clipping, degenerate/NaN/culled triangles, padded row pitch + non-zero `min_y`, and 150-iteration rapid alternating-band stress test) + `wasm32-unknown-unknown` `cargo check` (0 warnings in `d3d/parallel.rs`) + `25` non-Node `sims-compiler` tests + `31/31` `sims-native-host` tests (including real-`Sims.exe` Wasmtime differential test proving bit-exactness of all 9 D1 kernels `op = 32..=40` with non-uniform per-tile grids across rotations and all `0x478f70` subtile branches + D3 idle-to-pan/hysteresis/restore/ForceInvalidate/`off` tests); `0` clippy warnings in all Phase D files; rebuilt `sims-aot-compiler.x86_64`, `sims-native-host.x86_64`, `sims_guest.{wasm,meta.json,blocks.bin,aarch64.cwasm,x86_64.cwasm}`, and `sims-r36h.aarch64` (`6.6 MiB`, `GLIBC <= 2.34`, `0` Cranelift); x86_64 headless cold boot to Neighborhood 1 (`non_black=100.0%`, `op=35: 1,031 ok/0 fb`, `op=36: 5 ok/0 fb`, `0` traps) + warm-start Snapshot v4 restore (`324.25 ms`, `101.70 MiB RAM`) + 10 live frames (`780.03 ms`, `non_black=100.0%`, `RSS=200.7 MiB`, `0` traps) verified.
  * **Verified Live R36H Hardware Results (M3.14 Phase A–D, 2026-12-08, `SIMS_LANG="Thai"`, `SIMS_PAN_MODE="smooth"`, `SIMS_GPU_SMOOTH_PAN="0"`, `SIMS_PAN_LOD="auto"`)**:
    * **Unprofiled Live FPS**: Neighborhood **`52–57`**, Play **`28.6–33.2–42.3`** (sustained 30+ FPS), Dense Pan **`2–6–8`** (`6.2–7.8–9.6` in `sims.log`, `11.6–18.4` medium/open — **`~2.5–3×`** faster than pre-M3.14 `2.0–3.6` / `2–4–6` baseline), RSS **`303–343 MiB`**, zero tearing/bouncing/visual glitches.
    * **Profiled 91.04s Dense Pan Breakdown (`SIMS_PROFILE="1"`, `227` scroll frames)**: `Pass0DrawSkip (op=30)`: `227/227` skipped (`100%`), `HouseViewerSmoothPan (op=31)`: `ticks=565, scrolls=227, stops=4`, `DynamicPanLOD`: `activations=6, deactivations=6, shadow_skips=67,816, gc_defers=216, invalidates=4`, D1 kernels `op=32..=40`: `3.05M` calls with `0` fallbacks on `op=32,33,34,35,36,37,39` (`434/671,285` = `0.06%` on `op=40`). Remaining dense-pan ceiling (`~130–185 ms/pan-frame`) is governed by `~19,500` micro-kernel Wasm→Rust FFI crossings/pan-frame (`~60–65 ms/f`), outer tile/object traversal in `0x4ad6cc`/`0x4af05b` (`~90 ms/f`), and `D3D` + `Surface_Blt` (`~23 ms/f`).

### M3.15 Future Panning Roadmap (Deferred — Optional Post-M3.14 Optimization)

* **Why Pause Here at M3.14 Phase D**:
  * Play mode already sustains **30+ FPS** (`28.6–33.2–42.3`), Neighborhood hits **`52–57 FPS`**, and Dense Pan improved **~2.5–3×** (`2–6–8` / `6.2–7.8–9.6 FPS`, `11.6–18.4 FPS` in open areas) with stable visuals (zero tearing, bouncing, or shadow corruption).
  * Pushing Dense Pan further requires either offscreen/curved-mask compositor interception or intrusive outer-loop/FFI architectural changes with higher regression risk, so they are deferred to a dedicated future milestone.
* [ ] **E1 — True Curved-HUD 60 FPS GPU Smooth Pan (Visual 60 FPS, Low Renderer Risk)**:
  * **Why**: A flat horizontal split at `y = 500` tore the image and drew a dark matte bar across the grass because The Sims 1's bottom-left curved HUD rises to `y ≈ 370` while grass extends to `y = 600` on the right (`SIMS_GPU_SMOOTH_PAN="0"`).
  * **Approach**: Capture the clean World framebuffer right before the curved UI layer composites over it (or apply a pixel-accurate curved UI/alpha mask on Mali-G31) so only World pixels glide at 60 FPS while the curved HUD stays locked motionless.
* [ ] **E2 — FFI Crossing Reduction + Outer-Loop Fusion (`12–20+` True CPU Pan FPS)**:
  * **Why**: Live profiling (`227` scroll frames) showed **`~16,000–16,500` unprofiled Wasm→Rust FFI calls/pan-frame** (`~32–45 ms/f`, plus `~20–30 ms/f` profiler tax when `SIMS_PROFILE="1"`) across leaf kernels (`Spr2DecodeRow`, `IsoPosSetupAndProject`, `IsoFloorLightLookup`, `IsoFloorSpan`, `IsoWallFlagsRot`, `IsoWallCols`), plus **`~70–85 ms/f`** spent inside outer tile/object traversal (`0x4ad6cc`/`0x4adabb`/`0x4af05b`) and unhooked SPR2 pixel loops (`0x4ca790`/`0x4ca8f1`), with `D3D + Surface_Blt` at `~10–12 ms/pan-f`.
  * [x] **E2.1 — Dirty-Rect Top-Cull + Empty-Tile Skip + 4 Inline Wasm Leaves + Shared Host Flags + D3D Area Gate (Verified on PC & Live R36H Hardware, 2026-12-09)**:
    * Added reserved `HOST_FLAGS_ADDR = 0x00a2_4000` (`4 KiB`, `SNAP_VERSION = 5`, zero-cleared on restore) carrying `+0x00` `pan_lod_active`, `+0x04` `iso_cull_disabled` (`--no-iso-cull` / `SIMS_ISO_CULL="1"`), and `+0x08` inline shadow-skip counter drained by `op=31`.
    * Fixed missing Loop 1 `rect.top` cull at `0x4ad76a -> 0x4ad798` inside `0x4ad6cc` (`Kernel::IsoBoundsSearch`) and added bounds-guarded empty-tile fast-skip at `0x4adba1 -> 0x4aedfc` inside `0x4adabb` (`Kernel::IsoFloorTileSkip`, FNV-1a `0xac54a8f6923c115a`, bypassing 6 helper calls per empty tile).
    * Replaced 4 ultra-hot leaf kernels (`0x4aef32`, `0x46755a` with `0xfffb` fallback, `0x4a9e60`, `0x4b97eb`) with 0-FFI whole-function inline Wasm in `fast_leaf.rs`, added 0-FFI inline `pan_lod_active` pre-check at `0x4b14c7` (`IsoShadowSpan`), added profile-only `Spr2DecodeRow (op=32)` caller-VA histogram, and gated `d3d/parallel.rs` multi-tri dispatch behind `PARALLEL_MIN_TRIS_AREA = 1536`.
    * Set default `SIMS_LANG="Thai"` across `ports/sims/sims.cfg`, `ports/sims.sh`, and `ports/Sims_Config.sh` (preserving `SIMS_ISO_CULL`).
    * **Verified Live R36H Hardware (`SIMS_PROFILE="0"`, `SIMS_ISO_CULL="1"`, `SIMS_PAN_LOD="auto"`, `fps_cap=30`)**: Dense Pan OSD jumped **`2–6–8` → `6–8–10 FPS`** (3× min floor); `sims.log` Dense Pan **`6.2–7.8–9.6` → `8.6–10.8–12.2 FPS`** (~+38%); Medium/Open Pan **`14.0–19.8–23.0 FPS`**; Normal Play **`27.4–29.2/30 FPS`**; warmboot v5 restore **`2.94s`**; RSS **`305–341 MiB`**; **0 visual glitches**.
  * [ ] **E2.2 — SPR2 Outer-Loop Fusion (All 13 Callers of `0x668958`)**: Lift `0x4ca790`/`0x4ca8f1` (including unhooked per-pixel Z-test/palette loop), `0x4c4aee`/`0x4c4c5e`, `0x49ee29`, `0x4b75f8`/`0x4b7808`/`0x4b79e5`, and `0x49f41c`/`0x49a58d`/`0x49a7e6`/`0x49a9ff`/`0x49abbf` into native ARM64/NEON (`Spr2DecodeRow` FFI → `~0%`, estimated `-14–22 ms/f`).
  * [ ] **E2.3 — Floor/Terrain Rasterizer Fusion (`0x49d3f7` + `0x49dc44`, Opt A)**: Whole-function lift collapsing `IsoFloorSpan (op=12)` + `IsoWallCols (op=14)` + `IsoUvSpan (op=25)` + 2-pass dry-scan (`-11–16 ms/f`, target Dense Pan `13–19 FPS`).

---

## Phase 4: playOS / PortMaster Packaging & Release Verification

* [x] Create `/roms/ports/sims.sh` + `Sims_Config.sh` + `images/{sims,Sims_Config}-thumb.png` (512×512) + `sims.cfg`.
* [x] **Controls Fixes (`crates/native-host/src/input.rs` + `ports/Sims_Config.sh`)**:
  * Fixed `Select` (`b12` / `SwitchSim` `VK_SPACE`) and `Start` (`PlayPause` `F1` → speed / `P`) same-frame key drop by replacing immediate `down+up` taps with a timed multi-frame hold queue (`pending_keys`, 80 ms hold + 140 ms `F1`→speed gap).
  * Swapped `L2` / `R2` default wall bindings to **`L2` = Walls Up (`Home`)**, **`R2` = Walls Down (`End`)** in both `PadBindings::default()` and `Sims_Config.sh` defaults/presets.
* [x] **Nostalgic Loading Marquee & Thai Captions (`crates/native-host/src/splash.rs`)**:
  * Upgraded static loading captions to a smooth right-to-left scrolling **Marquee** bar (`~110 px/s` with soft edge fade & partial bottom-band restore) at the bottom of the splash.
  * When `--lang Thai`, renders authentic Thai loading phrases and *"กด Start เพื่อข้าม"* via `ThaiTextRenderer` (`NotoLoopedThai-{Regular,Bold}.ttf`).
* [x] Update `.github/workflows/release.yml` to bundle `Sims_Config.sh`, `Sims_Config-thumb.png`, and `NotoLoopedThai-{Regular,Bold}.ttf` (alongside `sims.sh`, `sims-thumb.png`, `sims-r36h.aarch64`, `sims.cfg`) into `sims-r36h-<tag>.zip` (never bundling copyrighted `gamedata/` or `.wasm`/`.cwasm`).
* [x] **Build Toolchain Speedup (`crates/native-host/Cargo.toml`, `compile_guest.rs`, `docker/Dockerfile.aarch64`, `docker/build-aarch64.sh`)**:
  * Enabled `wasmtime/parallel-compilation` under the host-only `jit` feature (`config.parallel_compilation(true)`, `RAYON_NUM_THREADS`-configurable), cutting 8-core ARM64 AOT to **`38.39s`** (`46.47s` total) with bit-exact `.cwasm` `SHA256` and ARMv8.0-A safety (`has_lse=0`, `has_pauth=0`, `use_bti=0`).
  * Enabled `lld` in local Docker (`sims1-r36h-aarch64-build:latest`) with cross-GCC `ld.lld` symlinks and env-only `RUSTFLAGS` (no `.cargo/config.toml` or CI changes), verified `Linker: Debian LLD 14.0.6`, `6.5 MiB`, `GLIBC <= 2.34`, `0` Cranelift symbols.
  * Added `[profile.release-fast]` (`inherits = "release"`, `lto = false`, `codegen-units = 16`, isolated `target/release-fast/` cache) + `docker/build-aarch64.sh --fast` (default stays `--release` `lto = "thin"`): cut warm incremental `cargo test --features jit` compile **`4m 03s → 26.37s`** (`~9.2×`), `compile_guest` **`4–7m → 3.42s`** (bit-exact `.cwasm` `SHA256`), and ARM64 `--fast` **`1m 40s → 45.69s`** (`6.7 MiB`, `0` Cranelift) without invalidating `target/release/`.
* [x] **Warm-Start Snapshot Rename (`warmboot.snap`) & Inverted Right Stick Pan (`SIMS_PAN_INVERT="1"`)**:
  * Renamed default snapshot path from `warmboot_v1.snap` to `warmboot.snap` across `ports/sims.sh` (with automatic one-time `mv warmboot_v1.snap -> warmboot.snap` migration), `ports/Sims_Config.sh` (also preserving `SIMS_PAN_*` keys on save/reset), and `README.md`.
  * Added `SIMS_PAN_INVERT="1"` (`--pan-invert`) in `ports/sims/sims.cfg`, `ports/sims.sh`, `crates/native-host/src/{main,input}.rs`, inverting Right Stick X/Y (`-rx, -ry`) across both in-Lot Smooth Pan and out-of-Lot/Classic arrow-key panning.
* [ ] Run full playOS E2E verification (launch from `playfe` → play → save → exit cleanly back to `playfe` within 0.1s, no orphan audio/input locks).
