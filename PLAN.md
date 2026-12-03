# PLAN.md — The Sims 1 Native ARM64 Port for R36H (Phased Blueprint)

This roadmap guides subsequent sessions working inside `/mnt/d/r36h/sims1` to bring **The Sims 1: Complete Collection (v1.9.1.0)** to **R36H / playOS** using **`Wasmtime AOT ARM64 (runtime-only)` + `crates/runtime` (Native Rust) + `crates/native-host` (SDL2/GLES2/ALSA/POSIX)**.

> **Phase 0 Status: COMPLETE** (`build_cache/sims_guest.wasm` + `build_cache/sims_guest.aarch64.cwasm` + `build_cache/sims_guest.json` verified and ready).
> **Phase 1 Status: COMPLETE** (Verified on x86_64 headless + physical R36H `playOS` Kernel `4.4.189`: `Mali-G31` KMSDRM GLES2 + `44100 Hz` ALSA audio + `GO-Super Gamepad` → Neighborhood 1 at **`320.6 MiB` RSS**, `0 MB` swap, baseline **`3.4 – 7.0 FPS`**, plus lossless `800×600` Makin' Magic splash auto-crop, warm-start snapshot `~4.5s`, and 60 FPS `.cur` cursor overlay).
> **Phase 2.2 Status: COMPLETE** (Native Thai `CP874` + Locale `0x41e` + Multi-Slot GDI `SelectObject`/`DIBSection` + pure-Rust `rustybuzz`/`ab_glyph_rasterizer` `NotoLoopedThai` verified both headless and live on physical R36H).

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

### 2.1 Gamepad-to-Mouse & Handheld UX (`crates/native-host/src/input.rs` + `display.rs`)
* **Left Analog Stick**: Virtual mouse cursor with acceleration curve; hold **`L2`** for precision slow-aim mode.
* **Right Analog Stick**: Camera pan (emulates right-button drag or arrow keys).
* **Face Buttons (`GO-Super Gamepad`: `b0`=B, `b1`=A, `b2`=X, `b3`=Y)**:
  * `A` (`b1`) = Left Mouse Click (hold to drag walls/floors)
  * `B` (`b0`) = Right Mouse Click / Cancel (or hold + stick to pan)
  * `X` (`b2`) = Space (switch Sim) / Rotate object in Buy/Build
  * `Y` (`b3`) = Toggle **1:1 Pixel Zoom Magnifier** centered around cursor (critical for reading small text and clicking small pie-menu / buy icons on 3.5" display!)
* **Shoulders & D-Pad**:
  * `L1` / `R1` = Zoom in/out (`+`/`-`) or Rotate camera (`<`/`>`)
  * `D-Pad Left/Right` = Game speed (`1`/`2`/`3`), `D-Pad Down` = Pause (`P`), `D-Pad Up` = Cycle Live/Buy/Build (`F1`/`F2`/`F3`)
  * `Select + Start` = Clean quit / Save prompt or on-screen quick menu.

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

## Phase 3: RK3326 Performance Optimization & ARM64 NEON Kernels

* Profile CPU hot functions on physical R36H (`perf` or lightweight host timer instrumentation).
* Recompile `.cwasm` with `-C address-map=n` (shaves ~23 MiB off `.cwasm` footprint) and test `-O opt-level=2` vs `-O opt-level=s` (smaller I-cache footprint often runs faster on Cortex-A35's 32 KB L1I!).
* Expose native host fast-paths for hottest guest routines (via `crates/compiler/src/translate/kernels.rs` → native Rust/ARM64 NEON imports):
  1. `0x498830` & `0x499b54` (16-bit RGB565 alpha compositor — #1 CPU consumer at 78%+ guest share)
  2. `crates/runtime/src/graphics/raster.rs` & `graphics/d3d/raster.rs` (NEON-accelerated span blitting & D3D3 triangle rasterizer)
* Target: Smooth **25–30+ FPS** during residential gameplay and camera panning on RK3326.

---

## Phase 4: playOS / PortMaster Packaging & Release Verification

* Create `/roms/ports/sims.sh` launcher + `images/sims-thumb.png` (512×512).
* Bundle `sims-r36h.aarch64`, `sims_guest.aarch64.cwasm`, `sims.cfg`, `NotoLoopedThai-Regular.ttf` into `/roms/ports/sims/` with clean user instructions for supplying their own `gamedata/` (excluding 1080p overrides automatically at runtime).
* Run full playOS E2E verification (launch from `playfe` → play → save → exit cleanly back to `playfe` within 0.1s, no orphan audio/input locks).
