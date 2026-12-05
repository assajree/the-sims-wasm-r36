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

## Phase 3: RK3326 Performance Optimization & ARM64 NEON Kernels — 🚧 IN PROGRESS (M3.1–M3.11 Verified; M3.12 Panning Focus Next)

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
* [ ] Run full playOS E2E verification (launch from `playfe` → play → save → exit cleanly back to `playfe` within 0.1s, no orphan audio/input locks).
