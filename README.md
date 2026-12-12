<div align="center">
  <img src="ports/images/sims-thumb.png" alt="The Sims 1 R36H/R36S Native ARM64 Port" width="220" />
  <h1>The Sims 1: The Complete Collection — R36H / R36S Native ARM64 Port</h1>
  <p>
    <strong>Native ARM64 AOT port of <em>The Sims 1: The Complete Collection (v1.9.1.0)</em> for RK3326 handheld consoles (R36H / R36S running dArkOS / ArkOS / PlayOS)</strong><br />
    Built on top of <a href="https://github.com/NickStarlight/the-sims-wasm">NickStarlight/the-sims-wasm</a> (WTFPL)
  </p>
</div>

---

Instead of emulating x86 at runtime (Box86/Wine) or running a heavy browser engine on a 1 GB RAM handheld, this port statically translates the original `Sims.exe`, `gimex.dll`, and `ijl10.dll` into WebAssembly 1.0 and ahead-of-time (AOT) compiles them into native **ARM64 machine code** via **Wasmtime 51** (runtime-only, zero Cranelift JIT on device), driven by a lightweight native Rust host (`SDL2` KMSDRM + `OpenGL ES 2.0` + `ALSA`).

> *Screenshots from physical R36H hardware will be added here soon.*

---

## Key Highlights & Benchmarks (Physical R36H)

Measured on a physical **R36H (`RK3326`, Quad-Core Cortex-A35 @ 1.3 GHz, Mali-G31 MP2, 1 GB DDR3L, PlayOS Kernel 4.4.189)**:

| Metric | Cold Boot (Initial) | Warm-Start Snapshot (Subsequent Launches) |
| :--- | :---: | :---: |
| **Boot to Neighborhood** | ~235 s | **~3–4.5 s** (~52× faster) |
| **Resident Memory (RSS)** | ~352 MiB | **~293–322 MiB** (`0 MB` swap) |
| **Native Host Binary** | `6.6 MiB` (`aarch64`, 0 Cranelift symbols) | `6.6 MiB` |
| **Precompiled Guest AOT** | `78.5 MiB` (`OptLevel::Speed`, no addrmap) | `78.5 MiB` (mmap-loaded) |
| **Live Gameplay FPS** | Neighborhood **`52–57`**, Live Play **`43–60`**, Dense Pan **`8–16`** (Play) / **`10–16`** (Pause) / **`16–24`** (Buy) | `SIMS_LANG="Thai"`, `SIMS_PAN_LOD="auto"`, `SIMS_ISO_CULL="1"` |
| **Cursor & OSK Overlay** | Hardware-composited **60 FPS** GLES2 `.cur` + OSK | All 46 Win32 `.cur` handles preserved |

### Notable Port Features
* **Architecture-Independent Warm-Start Snapshot (`x86_64` ↔ `ARM64`)**: Serializes 32-bit guest RAM (coalesced non-zero 4 KiB runs), 16 Wasm register globals, `sims_runtime::{Process, Kernel}`, and all loaded `.cur` handles. Resumes mid-function via `sims_guest.blocks.bin` + `runAt` with no Wasm stack serialization.
* **Zero-Cold-Boot After Saving**: Tolerates the ~3.6 KiB `UserData/options.iff` tail that `Sims.exe` appends on in-game Exit (via append-only prefix CRC32) and automatically refreshes `warmboot.snap` ~2.5 s after real house saves (automatically migrates legacy `warmboot_v1.snap`).
* **Configurable Nostalgic Splash**: During warm-start, plays the classic `800×600` *Makin' Magic* loading screen (`setup.bmp` / `setupth.bmp`) with `Music/Modes/Load/loadloop.wav` and cycling classic captions for `SIMS_SPLASH_SECONDS` (default `30 s`, press `Start` to skip immediately, or set `0` for instant entry).
* **60 FPS Screen-Pixel 1:1 Cursor Overlay & GPU FPS OSD**: Intercepts `user32.dll!LoadCursorFromFileA` / `SetCursor` / `ShowCursor` and composites crisp `GL_NEAREST` `.cur` sprites on the GPU at 60 FPS independently of guest render rate, supporting both `0.8×` fit (`800×600 → 640×480`) and `1:1` pixel zoom (`Select + R3`), plus an optional top-right GPU FPS badge (`SIMS_SHOW_FPS="1"`).
* **GPU-Composited On-Screen Keyboard (`R3`)**: Built-in handheld virtual keyboard (`QWERTY`, `0–9`, symbols, `Shift`, `Space`, `Del`, `OK`) toggled with `R3`, dockable at bottom or top (`L1`/`R1`), with OS-aware OK/Back buttons and near-zero CPU overhead (re-uploads texture only on selection changes).
* **RK3326 Performance Suite (M3.14 & M3.15 E2)**: Whole-function ARM64 NEON SPR2 & Floor/Terrain rasterizers, 0-FFI inline Wasm leaf kernels, isometric top-cull & empty-tile fast-skip (`SIMS_ISO_CULL`), native MP3 offload (`symphonia`), 4-band area-gated multi-core D3D rasterizer, Analog Direct-Delta Smooth Pan, configurable `10/15/20/30/60` FPS cap (`SIMS_FPS_CAP`), and `SIMS_PAN_LOD="auto"` dynamic pan LOD.
* **Native Thai Localization (`SIMS_LANGUAGE=Thai`)**: Full `CP874` (TIS-620) & Thai locale (`0x41e`) support with a zero-sysroot pure-Rust GDI `DrawTextA` shaper/rasterizer (`rustybuzz` + `ab_glyph_rasterizer` + `NotoLoopedThai`), rendering Thai vowels and tone marks cleanly without C FreeType dependencies.
* **On-Device Config TUI (`Sims_Config.sh`)**: Native `/dev/tty1` `dialog` + `gptokeyb` configurator sitting beside `sims.sh` for switching presets, remapping any gamepad button (`controls.cfg`), tuning `sims.cfg`, and clearing snapshots.
* **Zero-Sysroot Native Host**: Dynamically loads `libSDL2-2.0.so.0` via `dlopen` and GLES 2.0 via `SDL_GL_GetProcAddress`, keeping `NEEDED` libraries minimal (`libc`, `libm`, `libgcc_s`).
* **Strict Read-Only Game Data**: Original game files are never modified; all saves, registry writes, VFS caches, and snapshots are isolated inside `saves/`. Loose 1080p widescreen patch overrides under `UIGraphics/` are automatically ignored so the engine uses clean native `800×600` assets from `UIGraphics.far`.

---

## Target Hardware

| Component | Specification |
| :--- | :--- |
| **Device** | R36H (`HL-R36H-V20`) / R36S |
| **SoC** | Rockchip RK3326 (Quad-Core ARM Cortex-A35 @ 1.3 GHz, `aarch64`) |
| **GPU** | ARM Mali-G31 MP2 (OpenGL ES 2.0 / EGL KMSDRM) |
| **RAM** | 1 GB DDR3L |
| **Display** | 3.5" IPS, `640×480` (4:3) |
| **OS** | dArkOS / ArkOS / PlayOS (`aarch64` Linux, Kernel `4.4.189`) |
| **Gamepad** | `GO-Super Gamepad` (`odroidgo3-joypad`) |

---

## Installation & Setup (R36H / R36S)

### Requirements
You must own a copy of **The Sims 1: The Complete Collection (v1.9.1.0)**. This repository does **not** distribute `Sims.exe`, game DLLs, asset archives, or precompiled `.wasm` / `.cwasm` binaries derived from copyrighted executables.

> *The Sims: Legacy Collection* (Steam) and SafeDisc-encrypted executables are not supported.

### Quick Start (Using GitHub Releases — No Docker or Rust Required)
1. Download `sims-r36h-v*.zip` and your PC's builder (`sims-builder-win-x86_64.exe` for Windows or `sims-builder-linux-x86_64` for Linux) from **[Releases](https://github.com/assajree/the-sims-wasm-r36/releases)**.
2. Extract `sims-r36h-v*.zip` into `/roms/ports/` on your R36H/R36S SD card.
3. Compile your local copy of *The Sims: Complete Collection* into the 3 ARM64 AOT artifacts:
   * **Windows**: Drag & drop your `The Sims` folder onto `sims-builder-win-x86_64.exe` (or run `sims-builder-win-x86_64.exe "C:\Path\To\The Sims" .\out`).
   * **Linux**: `./sims-builder-linux-x86_64 "/path/to/The Sims" ./out`
4. Copy the 3 generated files (`sims_guest.aarch64.cwasm`, `sims_guest.meta.json`, `sims_guest.blocks.bin`) into `/roms/ports/sims/`.
5. Copy your original game data into `/roms/ports/sims/gamedata/` and launch **sims** from the **Ports** menu.

### Directory Layout on SD Card (`/roms/ports/`)

```text
/roms/ports/
├── sims.sh                             # Main launcher (chmod 755, Unix LF)
├── Sims_Config.sh                      # On-device TUI Config & Gamepad Remapper
├── images/
│   ├── sims-thumb.png                  # 512x512 Cover Art for the Ports menu
│   └── Sims_Config-thumb.png           # 512x512 Cover Art for Sims_Config
└── sims/
    ├── sims-r36h.aarch64               # Native ARM64 Rust host (Wasmtime 51 runtime-only)
    ├── sims_guest.aarch64.cwasm        # Precompiled AOT ARM64 guest binary
    ├── sims_guest.meta.json            # Compact linker & module metadata
    ├── sims_guest.blocks.bin           # Compact function block table for Warm-Start resume
    ├── sims.cfg                        # User configuration
    ├── controls.cfg                    # Optional custom gamepad bindings (from Sims_Config.sh)
    ├── fonts/                          # Optional NotoLoopedThai-{Regular,Bold}.ttf for Thai UI
    ├── saves/                          # Auto-created isolated writable overlay & snapshots
    └── gamedata/                       # Your copy of The Sims: Complete Collection (read-only)
        ├── Sims.exe
        ├── gimex.dll
        ├── ijl10.dll
        ├── GameData/
        ├── UIGraphics/
        ├── Music/
        ├── SoundData/
        ├── ExpansionPack*/
        └── UserData*/
```

### Configuration (`ports/sims/sims.cfg` & `Sims_Config.sh`)

You can configure everything directly on the R36H via **Sims_Config** in the **Ports** menu, or edit `/roms/ports/sims/sims.cfg`:

| Variable | Default | Description |
| :--- | :--- | :--- |
| `SIMS_LANG` | `Thai` | Game language (`Thai` or `USEnglish`) |
| `SIMS_FILTER` | `linear` | GLES2 scaling filter for `800×600 → 640×480` (`linear` or `nearest`) |
| `SIMS_AUDIO_RATE` | `44100` | ALSA audio output sample rate (Hz) |
| `SIMS_CURSOR_SCALE` | `1.0` | Screen-Pixel 1:1 cursor scale multiplier |
| `SIMS_CURSOR_SPEED` | `480` | Left Analog Stick max virtual mouse speed (px/sec) |
| `SIMS_SWAP_AB` | `auto` | A/B click mapping (`auto` follows OS OK button on dArkOS / ArkOS / PlayOS, `a`, or `b`) |
| `SIMS_SPLASH_SECONDS` | `30` | Nostalgic loading splash duration on warm-start (`0` = instant, press `Start` to skip) |
| `SIMS_FONT_BOOST` | `0` | Optional Thai GDI font size boost (`0`, `1`, `2`, ...) |
| `SIMS_SHOW_FPS` | `0` | Show top-right GPU-composited Guest FPS badge (`0` = off, `1` = on) |
| `SIMS_FPS_CAP` | `30` | Target FPS cap (`10`, `15`, `20`, `30`, or `60`; auto-bypassed during loading) |
| `SIMS_FPS_CAP_MODE` | `guest` | FPS cap scope (`guest` keeps 60 Hz cursor/OSK, `both` caps guest + GPU for max battery) |
| `SIMS_PAN_MODE` | `smooth` | Right Stick camera pan mode (`smooth` Analog Direct-Delta or `classic` arrow keys) |
| `SIMS_PAN_SPEED` | `320` | Max Analog Smooth Pan speed in guest px/sec (`120..800`) |
| `SIMS_PAN_INVERT` | `1` | Invert Right Stick X/Y camera pan (`1` = inverted, `0` = normal) |
| `SIMS_GPU_SMOOTH_PAN` | `0` | Experimental Dual-Layer 60 FPS GPU Smooth Pan (`0` = off, `1` = on) |
| `SIMS_PAN_LOD` | `auto` | Dynamic Pan LOD during heavy Lot panning (`auto` = engage when pan frame > 50 ms & restore on stop, `off` = disabled) |
| `SIMS_ISO_CULL` | `1` | Isometric top-cull & empty-tile fast-skip (`1` = enabled, `0` = disabled via `--no-iso-cull`) |

---

## Controls (`GO-Super Gamepad` — Default Preset)

*(All buttons below can be customized anytime using **Sims_Config.sh** → `controls.cfg`.)*

| Input | Action |
| :--- | :--- |
| **Left Analog Stick** | Move virtual mouse cursor (non-linear acceleration curve) |
| **Right Analog Stick** | Camera pan (`Up` / `Down` / `Left` / `Right`) |
| **D-Pad Up / Down** | Camera Zoom In / Out (`+` / `-`) |
| **D-Pad Left / Right** | Rotate Camera Left / Right (`,` / `.`) |
| **OK (`A` or `B`, OS auto)** | Left Mouse Click (hold to drag) |
| **Back (opposite of OK)** | Right Mouse Click / Cancel |
| **X** (`b2`) | Toggle Build Mode (`F3` ↔ `F1` Live) |
| **Y** (`b3`) | Toggle Buy Mode (`F2` ↔ `F1` Live) |
| **L1 / R1** (`b4` / `b5`) | Game Speed Down (`3→2→1→P`) / Up (`P→1→2→3`) |
| **L2 / R2** (`b6` / `b7`) | Wall Mode Up (`Home`) / Down (`End`) |
| **L3** (`b14`) | Toggle Floor Up / Down (`PageUp` / `PageDown`) |
| **R3** (`b15`) | Toggle **On-Screen Keyboard (OSK)** |
| **Select** (`b12`) | `Space` (Switch Sim / Rotate object) |
| **Start** (`b13`) | Smart Play/Pause (`P` ↔ last speed; returns to Live from Buy/Build) & Skip Splash |
| **Select + R3** | Toggle **1:1 Pixel Zoom** centered on cursor |
| **Select + Start** | Clean quit |

> **While On-Screen Keyboard (`R3`) is open:**
> * **D-Pad / Left Stick**: Move selection (with hold auto-repeat)
> * **OK (`B` or `A`, OS auto)**: Type selected key
> * **Y** (`b3`): Backspace (`DEL`) · **X** (`b2`): Toggle `Shift` (`ABC`/`abc`)
> * **L1 / R1**: Switch keyboard position (**Bottom ↔ Top**)
> * **Start**: Send `Enter` (`OK`) and close · **Back / R3**: Close keyboard (`Select + Start` still quits)

---

## Architecture

```text
Offline Build (x86_64 Linux Host + Docker)
  Sims.exe + gimex.dll + ijl10.dll (v1.9.1.0)
                    │
                    ▼  crates/compiler (compile_guest)
             sims_guest.wasm  (62.2 MiB, WASM 1.0 MVP)
                    │
                    ▼  Wasmtime 51 AOT (--target aarch64-unknown-linux-gnu, -O2)
      sims_guest.aarch64.cwasm (113.5 MiB) + sims_guest.meta.json + sims_guest.blocks.bin

Runtime on R36H (ARM64 / dArkOS, ArkOS, PlayOS — 1 GB RAM)
      sims-r36h.aarch64 (5.4 MiB, Wasmtime 51 runtime-only, 0 Cranelift)
         ├── SharedGuestMemory (single 4 GiB mmap shared across cooperative guest threads)
         ├── sims_runtime (native Rust Win32 / DirectDraw / D3D3 / DirectSound / Registry / VFS)
         ├── Read-only mmap FdPool + Persistent VFS Index + Isolated Save Journal
         ├── Warm-Start Snapshot Manager + Nostalgic Splash Player
         └── SDL2 KMSDRM + Mali-G31 GLES2 (RGB565 + 60 FPS .cur overlay) + ALSA + Gamepad
```

### Repository Layout

| Path | Description |
| :--- | :--- |
| `crates/compiler` | Upstream Rust x86 PE → WebAssembly static translator (coarser yield intervals tuned for AOT) |
| `crates/runtime` | Upstream Rust Win32/DDraw/D3D3/Audio runtime + snapshot serialization & zero-copy I/O |
| `crates/native-host` | Standalone R36H native Linux/ARM64 host crate (`[workspace]` isolated from upstream root `Cargo.toml`) |
| `ports/` | R36H / PortMaster launcher scripts (`sims.sh`, `Sims_Config.sh`), default `sims.cfg`, and Ports menu cover art |
| `docker/` | Debian 12 Bookworm (`rust:1.88-slim` + `lld`) ARM64 cross-compilation Dockerfile and build script |
| `PLAN.md` / `KNOWLEDGE.md` | Phased engineering roadmap and reverse-engineering / empirical findings |

---

## Building from Source

Builds are self-contained inside Docker (`sims1-r36h-aarch64-build:latest` based on `rust:1.88-slim`, glibc 2.36 + `lld` — compatible with ARM64 Linux distributions using glibc ≥ 2.36).

### 1. Cross-Compile Native ARM64 Host (`sims-r36h.aarch64`)

```bash
./docker/build-aarch64.sh
```

This builds the `sims1-r36h-aarch64-build:latest` Docker image (with `gcc-aarch64-linux-gnu` + `lld`) and outputs the stripped binary (`build_cache/sims-r36h.aarch64`, ~6.5 MiB) compiled with `--no-default-features --target aarch64-unknown-linux-gnu` so Cranelift is completely excluded from the handheld executable.

### 2. Translate Game Binaries & Parallel Cross-AOT to ARM64

Provide a read-only mount to your copy of *The Sims: Complete Collection* using the same Docker image and Cargo cache (enables `wasmtime/parallel-compilation` across all CPU cores with `OptLevel::Speed` + `generate_address_map(false)`; avoid `OptLevel::SpeedAndSize` / `-Os`, which is ~1.5× slower on translated x86→WASM):

```bash
docker run --rm \
  -v "$PWD":/work -w /work/crates/native-host \
  -v "/path/to/The Sims":/gamedata:ro \
  -v sims1-cargo-cache:/cargo-cache \
  -e RUSTUP_HOME=/cargo-cache/rustup \
  -e CARGO_TARGET_DIR=/cargo-cache/target \
  sims1-r36h-aarch64-build:latest bash -c '
    export PATH="/usr/local/cargo/bin:$PATH"
    cargo run --release --features jit --bin compile_guest -- /gamedata /work/build_cache
  '
```

This generates `sims_guest.aarch64.cwasm`, `sims_guest.meta.json`, and `sims_guest.blocks.bin` in one step (set `RAYON_NUM_THREADS` to cap parallel AOT threads if needed).

---

## Roadmap

See [`PLAN.md`](PLAN.md) and [`KNOWLEDGE.md`](KNOWLEDGE.md) for full engineering details.

- [x] **Phase 0**: Validate x86 → WASM 1.0 → Wasmtime 51 ARM64 AOT pipeline on RK3326 Cortex-A35.
- [x] **Phase 1**: Native ARM64 host MVP — KMSDRM GLES2, 44.1 kHz ALSA audio, 60 FPS `.cur` overlay, boot profiler, read-only `mmap` I/O, Warm-Start Snapshot (`~235s → 4.5s`), post-save auto-refresh, and Nostalgic Splash.
- [x] **Phase 2**: Complete handheld gamepad controls (right-stick pan, D-Pad camera, OS A/B auto-swap, `Sims_Config.sh` TUI remapper, GPU FPS OSD) & **Native Thai (`CP874` + `rustybuzz` GDI `DrawTextA`)** rendering.
- [x] **Phase 3**: RK3326 in-game FPS optimization — ARM64 NEON alpha/color-key blitters, zero-copy guest-RAM Blit/D3D, inline Wasm leaf kernels (`StringHash`, `_ftol`, bucket scan), native `symphonia` MP3 offload, and uncontended `CriticalSection` fast-path (Neighborhood **30 FPS**, Pause **22–24 FPS**, Buy/Build **22 FPS**, Play **2–16 FPS**, `~337 MiB` RSS).
- [ ] **Phase 4**: Clean dArkOS / ArkOS / PlayOS (PortMaster) packaging & release polish.

---

## Compatibility, License & Credits

* **Upstream Project**: Huge thanks to **[NickStarlight/the-sims-wasm](https://github.com/NickStarlight/the-sims-wasm)** for creating the original x86-to-WASM compiler and Win32/DirectX Rust runtime that makes this handheld port possible.
* **Source Code License**: Licensed under the **[WTFPL](https://www.wtfpl.net/about/)**, matching upstream.
* **Disclaimer**: *The Sims* and all related game assets are trademarks and copyrights of Electronic Arts / Maxis. No copyrighted game binaries or assets are included in this repository. For the modern official Windows release, support EA by purchasing [The Sims: Legacy Collection on Steam](https://store.steampowered.com/app/3314060/The_Sims_Legacy_Collection/).
