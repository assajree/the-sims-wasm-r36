<div align="center">
  <img src="ports/images/sims-thumb.png" alt="The Sims 1 R36H/R36S Native ARM64 Port" width="220" />
  <h1>The Sims 1: The Complete Collection — R36H / R36S Native ARM64 Port</h1>
  <p>
    <strong>Native ARM64 dual-backend port of <em>The Sims 1: The Complete Collection (v1.9.1.0)</em> for RK3326 handheld consoles (R36H / R36S running dArkOS / ArkOS / PlayOS)</strong><br />
    Built on top of <a href="https://github.com/NickStarlight/the-sims-wasm">NickStarlight/the-sims-wasm</a> (WTFPL)
  </p>
</div>

---

Instead of emulating x86 at runtime (Box86/Wine) or running a heavy browser engine on a 1 GB RAM handheld, this port statically translates the original `Sims.exe`, `gimex.dll`, and `ijl10.dll` into WebAssembly 1.0 and executes them natively on **ARM64** via either:

1. **Sharded `wasm2c` Native Shared Library (`sims_guest.aarch64.so`, `42 MiB`)** *(Recommended)* — 256-shard `clang -O2` output with hardware guard-page bounds checking, 0-FFI `KernelHost` calls, and a **host-side editable C override layer (`overrides/`)**; or
2. **Wasmtime 51 AOT (`sims_guest.aarch64.cwasm`, `78.5 MiB`)** *(No-Docker fallback)* — runtime-only Wasmtime engine with zero Cranelift JIT on device,

driven by a zero-sysroot native Rust host (`SDL2` KMSDRM + `OpenGL ES 2.0` + `ALSA`).

> *Screenshots from physical R36H hardware will be added here soon.*

---

## Key Highlights & Benchmarks (Physical R36H)

Measured on a physical **R36H (`RK3326`, Quad-Core Cortex-A35 @ 1.3 GHz, Mali-G31 MP2, 1 GB DDR3L, PlayOS Kernel 4.4.189)**:

| Metric | Cold Boot (Initial) | Warm-Start Snapshot v6 (Subsequent Launches) |
| :--- | :---: | :--- |
| **Boot to Neighborhood** | ~235 s | **~1.66 s** RAM restore (~3–4.5 s total launch) |
| **Resident Memory (RSS)** | ~352 MiB | **219.1–275.5 MiB** (`180–192 MiB` headless smoke, `0 MB` swap) |
| **Native Host Binary** | `6.9 MiB` (`aarch64`, `GLIBC <= 2.34`, 0 Cranelift) | Includes 11 host-linked C/NEON overrides (`overrides/src/*.c`) |
| **Compiled Guest Binary** | **`42 MiB`** (`sims_guest.aarch64.so`, ~68 ms `dlopen`) | Or `78.5 MiB` (`sims_guest.aarch64.cwasm` Wasmtime AOT fallback) |
| **Live Gameplay FPS (`wasm2c` `.so`)** | **Pause `59–60`**, **Buy `56–59–60`**, **Live Play `44–50–58`** *(PiP `10–12`)* | **Pause Pan `16–20`**, **Buy Pan `20–22–26`** (`16–24`), **Play Dense Pan `14–18`** (`13.6–19.2` log; `SIMS_LANG="Thai"`, `SIMS_PAN_LOD="auto"`, `SIMS_ISO_CULL="1"`) |
| **Cursor & OSK Overlay** | Hardware-composited **60 FPS** GLES2 `.cur` + OSK | All 46 Win32 `.cur` handles preserved |

### Notable Port Features
* **Dual-Backend Sharded `wasm2c` (`.so`) & Host-Side C Overrides (`overrides/`)**: Dynamically loads `sims_guest.aarch64.so` via `dlopen` with `WASM_RT_MEMCHECK_GUARD_PAGES=1` backed by `SharedGuestMemory` (4 GiB + 64 MiB `mmap`), while keeping Wasmtime `.cwasm` intact (`SIMS_BACKEND="auto"` or `--no-c-overrides` for A/B differential testing). Host-side C overrides (`overrides/src/*.c`) compile directly into `sims-r36h.aarch64`, so updating existing override functions never requires rebuilding `.so`.
* **Architecture-Independent Multi-Core LZ4 Warm-Start Snapshot (`SNAP_VERSION = 6`)**: Compresses 32-bit guest RAM, 16 register globals, `sims_runtime::{Process, Kernel}`, and `.cur` handles into ~44 MiB (`~1.8 s` write) and restores cleanly across both `x86_64 ↔ ARM64` and `wasmtime ↔ wasm2c`.
* **Manual Hotkey (`Select + L2`) & Modal-Guarded Post-Save Auto-Refresh**: Press `Select + L2` anytime to save `warmboot.snap` immediately with a minimalist `SAVING...` OSD; post-save auto-refresh tolerates `UserData/options.iff` / cancelled temp writes via SMS1 tail analysis, defers cleanly while transient modals (Create/Select-A-Family, dialogs) are open via `gWinMgr` vtable inspection, and pauses the host virtual clock across saves so DirectSound music never stutters.
* **Configurable Nostalgic Splash**: During warm-start, plays the classic `800×600` *Makin' Magic* loading screen (`setup.bmp` / `setupth.bmp`) with `Music/Modes/Load/loadloop.wav` and scrolling classic captions for `SIMS_SPLASH_SECONDS` (default `30 s`, press `Start` to skip immediately, or set `0` for instant entry).
* **60 FPS Screen-Pixel 1:1 Cursor Overlay & GPU FPS OSD**: Intercepts `user32.dll!LoadCursorFromFileA` / `SetCursor` / `ShowCursor` and composites crisp `GL_NEAREST` `.cur` sprites on the GPU at 60 FPS independently of guest render rate, supporting both `0.8×` fit (`800×600 → 640×480`) and `1:1` pixel zoom (`Select + R3`), plus an optional top-right GPU FPS badge (`SIMS_SHOW_FPS="1"`).
* **GPU-Composited On-Screen Keyboard (`R3`)**: Built-in handheld virtual keyboard (`QWERTY`, `0–9`, symbols, `Shift`, `Space`, `Del`, `OK`) toggled with `R3`, dockable at bottom or top (`L1`/`R1`), with OS-aware OK/Back buttons and near-zero CPU overhead.
* **RK3326 Performance Suite**: 0-FFI `KernelHost` across all 47 native kernels (`op = 1..=47`), whole-function ARM64 NEON SPR2 & Floor/Terrain rasterizers, inline Wasm leaf kernels, isometric top-cull & empty-tile fast-skip (`SIMS_ISO_CULL`), native MP3 offload (`symphonia`), 4-band area-gated multi-core D3D rasterizer, Analog Direct-Delta Smooth Pan, optional True Curved-HUD 60 FPS GPU Smooth Pan (`SIMS_GPU_SMOOTH_PAN="1"`, opt-in), configurable `10/15/20/30/60` FPS cap (`SIMS_FPS_CAP="20"` default), and `SIMS_PAN_LOD="auto"` dynamic pan LOD.
* **Native Thai Localization (`SIMS_LANGUAGE=Thai`)**: Full `CP874` (TIS-620) & Thai locale (`0x41e`) support with a zero-sysroot pure-Rust GDI `DrawTextA` shaper/rasterizer (`rustybuzz` + `ab_glyph_rasterizer` + `NotoLoopedThai`), rendering Thai vowels and tone marks cleanly without C FreeType dependencies.
* **On-Device Config TUI (`Sims_Config.sh`) & Zero-Sysroot Host**: Native `/dev/tty1` `dialog` + `gptokeyb` configurator (`controls.cfg`, `sims.cfg`, snapshot reset), dynamically loading `libSDL2-2.0.so.0` + GLES 2.0 via `dlopen` (`NEEDED`: `libc`, `libm`, `libgcc_s`).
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
You must own a copy of **The Sims 1: The Complete Collection (v1.9.1.0)**. This repository does **not** distribute `Sims.exe`, game DLLs, asset archives, or compiled `.wasm` / `.cwasm` / `.so` binaries derived from copyrighted executables.

> *The Sims: Legacy Collection* (Steam) and SafeDisc-encrypted executables are not supported.

### Option 1 (Recommended): Native `wasm2c` (`.so`) via Portable Builder (No Docker Required)

Provides faster Pause/Buy (`59–60 FPS`), higher Pan FPS (**Pause Pan `16–20`**, **Buy Pan `20–22–26`**, **Play Dense Pan `14–18`**), smaller guest binary (`42 MiB` vs `78.5 MiB`), and 11 host-linked C/NEON overrides (`overrides/src/*.c`):

1. Download `sims-r36h-v*.zip` and the portable `wasm2c` builder for your PC (`sims-wasm2c-builder-win-x86_64.zip` for Windows or `sims-wasm2c-builder-linux-x86_64.tar.gz` for Linux) from **[Releases](https://github.com/assajree/the-sims-wasm-r36/releases)**.
2. Extract `sims-r36h-v*.zip` into `/roms/ports/` on your SD card.
3. Extract `sims-wasm2c-builder-*` on your PC (keep the `toolchain/` folder next to `sims-builder`), then compile your legal copy of *The Sims: Complete Collection*:
   * **Windows**: **Drag & drop** your `The Sims` folder onto `sims-builder-win-x86_64.exe` (it automatically detects `toolchain/` and builds `sims_guest.aarch64.so` + `.meta.json` + `.blocks.bin` in `sims_r36h_out/`).
   * **Linux**: `./sims-builder-linux-x86_64 "/path/to/The Sims" ./out`
4. Copy the 3 generated files (`sims_guest.aarch64.so`, `sims_guest.meta.json`, `sims_guest.blocks.bin`) into `/roms/ports/sims/`.
5. Copy your original game data into `/roms/ports/sims/gamedata/` and launch **sims** from the **Ports** menu (`SIMS_BACKEND="auto"` automatically selects `sims_guest.aarch64.so`).

### Option 2 (Alternative — No Docker Required): Wasmtime AOT (`.cwasm`) via `sims-builder`

1. Download `sims-r36h-v*.zip` and your PC's standalone builder (`sims-builder-win-x86_64.exe` for Windows or `sims-builder-linux-x86_64` for Linux) from **[Releases](https://github.com/assajree/the-sims-wasm-r36/releases)**.
2. Extract `sims-r36h-v*.zip` into `/roms/ports/` on your R36H/R36S SD card.
3. Compile your local copy of *The Sims: Complete Collection* into the 3 ARM64 AOT artifacts:
   * **Windows**: Drag & drop your `The Sims` folder onto `sims-builder-win-x86_64.exe` (or run `sims-builder-win-x86_64.exe "C:\Path\To\The Sims" .\out`).
   * **Linux**: `./sims-builder-linux-x86_64 "/path/to/The Sims" ./out`
4. Copy the 3 generated files (`sims_guest.aarch64.cwasm`, `sims_guest.meta.json`, `sims_guest.blocks.bin`) into `/roms/ports/sims/`.
5. Copy your original game data into `/roms/ports/sims/gamedata/` and launch **sims** (`SIMS_BACKEND="auto"` automatically falls back to `.cwasm` when `.so` is absent).

### Directory Layout on SD Card (`/roms/ports/`)

```text
/roms/ports/
├── sims.sh                             # Main launcher (chmod 755, Unix LF)
├── Sims_Config.sh                      # On-device TUI Config & Gamepad Remapper
├── images/
│   ├── sims-thumb.png                  # 512x512 Cover Art for the Ports menu
│   └── Sims_Config-thumb.png           # 512x512 Cover Art for Sims_Config
└── sims/
    ├── sims-r36h.aarch64               # Native ARM64 Rust host (+ host-linked C overrides)
    ├── sims_guest.aarch64.so           # Primary sharded wasm2c shared library (Option 1)
    ├── sims_guest.aarch64.cwasm        # Optional Wasmtime AOT fallback (Option 2)
    ├── sims_guest.meta.json            # Compact linker & module metadata
    ├── sims_guest.blocks.bin           # Compact function block table for Warm-Start resume
    ├── sims.cfg                        # User configuration
    ├── controls.cfg                    # Optional custom gamepad bindings (from Sims_Config.sh)
    ├── fonts/                          # Optional NotoLoopedThai-{Regular,Bold}.ttf for Thai UI
    ├── saves/                          # Auto-created isolated writable overlay & warmboot.snap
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
| `SIMS_BACKEND` | `auto` | Guest backend: `auto` (prefers `sims_guest.aarch64.so` if present, else `.cwasm`), `wasm2c`, or `wasmtime` |
| `SIMS_LANG` | `Thai` | Game language (`Thai` or `USEnglish`) |
| `SIMS_FILTER` | `linear` | GLES2 scaling filter for `800×600 → 640×480` (`linear` or `nearest`) |
| `SIMS_AUDIO_RATE` | `44100` | ALSA audio output sample rate (Hz) |
| `SIMS_CURSOR_SCALE` | `1.0` | Screen-Pixel 1:1 cursor scale multiplier |
| `SIMS_CURSOR_SPEED` | `480` | Left Analog Stick max virtual mouse speed (px/sec) |
| `SIMS_SWAP_AB` | `auto` | A/B click mapping (`auto` follows OS OK button on dArkOS / ArkOS / PlayOS, `a`, or `b`) |
| `SIMS_SPLASH_SECONDS` | `30` | Nostalgic loading splash duration on warm-start (`0` = instant, press `Start` to skip) |
| `SIMS_FONT_BOOST` | `0` | Optional Thai GDI font size boost (`0`, `1`, `2`, ...) |
| `SIMS_SHOW_FPS` | `0` | Show top-right GPU-composited Guest FPS badge (`0` = off, `1` = on) |
| `SIMS_FPS_CAP` | `20` | Target FPS cap (`10`, `15`, `20`, `30`, or `60`; auto-bypassed during loading) |
| `SIMS_FPS_CAP_MODE` | `guest` | FPS cap scope (`guest` keeps 60 Hz cursor/OSK, `both` caps guest + GPU for max battery) |
| `SIMS_PAN_MODE` | `smooth` | Right Stick camera pan mode (`smooth` Analog Direct-Delta or `classic` arrow keys) |
| `SIMS_PAN_SPEED` | `320` | Max Analog Smooth Pan speed in guest px/sec (`120..800`) |
| `SIMS_PAN_INVERT` | `1` | Invert Right Stick X/Y camera pan (`1` = inverted, `0` = normal) |
| `SIMS_GPU_SMOOTH_PAN` | `0` | Opt-in True Curved-HUD 60 FPS GPU Smooth Pan (`0` = off, `1` = on) |
| `SIMS_PAN_LOD` | `auto` | Dynamic Pan LOD during heavy Lot panning (`auto` = engage when pan frame > 50 ms & restore on stop, `off` = disabled) |
| `SIMS_ISO_CULL` | `1` | Isometric top-cull & empty-tile fast-skip (`1` = enabled, `0` = disabled via `--no-iso-cull`) |
| `SIMS_AUTO_DIALOG_MOUSE` | `1` | Dialog & creation-screen auto-mouse (`1` = on by default, `0` = off; auto-snap & D-Pad navigation on popups, Help dialog with Right Analog scroll + `B` close, and Family/Sim creation screens) |

---

## Controls (`GO-Super Gamepad` — Default Preset)

*(All buttons below can be customized anytime using **Sims_Config.sh** → `controls.cfg`.)*

| Input | Action |
| :--- | :--- |
| **Left Analog Stick** | Move virtual mouse cursor (non-linear acceleration curve) |
| **Right Analog Stick** | Camera pan (`Up` / `Down` / `Left` / `Right`) |
| **D-Pad Up / Down** | Camera Zoom In / Out (`+` / `-`) |
| **D-Pad Left / Right** | Rotate Camera Left / Right (`,` / `.`) *(or select popup dialog buttons when `SIMS_AUTO_DIALOG_MOUSE="1"`)* |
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
| **Select + L2** | Manual Warm-Start Snapshot (`warmboot.snap` + `SAVING...` OSD) |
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
Offline Build (x86_64 Linux Host + Docker `sims1-r36h-aarch64-build:latest`)
  Sims.exe + gimex.dll + ijl10.dll (v1.9.1.0)
                    │
                    ▼  crates/compiler (compile_guest --keep-wasm)
             sims_guest.wasm  (42.2 MiB, WASM 1.0 MVP) + .meta.json + .blocks.bin
                    │
        ┌───────────┴───────────────────────────────────┐
        ▼  Option 1: Sharded wasm2c (clang -O2 + lld)   ▼  Option 2: Wasmtime 51 AOT (-O2)
  sims_guest.aarch64.so (42 MiB, 256 shards)      sims_guest.aarch64.cwasm (78.5 MiB)

Runtime on R36H (ARM64 / dArkOS, ArkOS, PlayOS — 1 GB RAM)
  sims-r36h.aarch64 (6.9 MiB, runtime-only, 0 Cranelift, hosts overrides/src/*.c)
     ├── dlopen(sims_guest.aarch64.so) [or Wasmtime .cwasm fallback]
     ├── SharedGuestMemory (single 4 GiB+64 MiB mmap, guard-page SIGSEGV, cooperative threads)
     ├── KernelHost (`op = 1..=47` 0-FFI kernels) + Host-Linked C Overrides (`overrides/`)
     ├── sims_runtime (Win32 / DirectDraw / D3D3 / DirectSound / Registry / CP874 + rustybuzz)
     ├── Read-only mmap FdPool + Persistent VFS Index + Multi-Core LZ4 Snapshot v6
     └── SDL2 KMSDRM + Mali-G31 GLES2 (RGB565 + 60 FPS .cur / OSK) + ALSA + Gamepad
```

### Repository Layout

| Path | Description |
| :--- | :--- |
| `crates/compiler` | Upstream Rust x86 PE → WebAssembly static translator (opt-in `native_mode` optimizations) |
| `crates/runtime` | Upstream Rust Win32/DDraw/D3D3/Audio runtime + snapshot serialization & zero-copy I/O |
| `crates/native-host` | Standalone R36H native Linux/ARM64 host crate (`[workspace]` isolated from upstream root `Cargo.toml`) |
| `overrides/` | Host-side editable C override layer (`overrides.txt`, `sims_guest_api.h`, `src/*.c`) & `wasm2c` runtime glue |
| `scripts/` | Sharded `wasm2c` builder (`build_wasm2c_so.sh`, `patch_wasm2c_overrides.py`) with 256 `.o` incremental caching |
| `ports/` | R36H / PortMaster launcher scripts (`sims.sh`, `Sims_Config.sh`), default `sims.cfg`, and Ports menu cover art |
| `docker/` | Debian 12 Bookworm (`rust:1.88-slim` + `clang` + `lld` + `WABT 1.0.42`) ARM64 cross-compile Dockerfile & script |
| `PLAN.md` / `plans/` / `KNOWLEDGE.md` | Concise active roadmap (`< 10 KB`), archived Phase 1–4 logs (`plans/archive-phase1-4.md`), and RE findings |

---

## Building from Source (Docker)

All cross-compilation and `wasm2c` tooling runs inside a self-contained Debian 12 Bookworm Docker image (`sims1-r36h-aarch64-build:latest` with `rust:1.88-slim`, glibc 2.36, `gcc-aarch64-linux-gnu`, `clang`, `lld`, `python3`, and **WABT `1.0.42`**). Always use this image consistently when mounting `sims1-cargo-cache` so `RUSTFLAGS` stays identical across builds.

### 1. Build the Cross-Compile Docker Image

```bash
docker build -f docker/Dockerfile.aarch64 -t sims1-r36h-aarch64-build:latest docker
```

### 2. Cross-Compile Native ARM64 Host (`sims-r36h.aarch64`)

```bash
./docker/build-aarch64.sh        # Release build (lto=thin) — required for FPS benchmarks & releases
./docker/build-aarch64.sh --fast # Optional release-fast (lto=false) for quick dev iteration
```

This builds `sims1-r36h-aarch64-build:latest` if needed, compiles `overrides/src/*.c` (Linux-only via `build.rs`), excludes Cranelift (`--no-default-features`), and verifies `ELF64 AArch64`, `GLIBC <= 2.34`, and `0` Cranelift symbols → `build_cache/sims-r36h.aarch64`.

> **Tip (Editing C Overrides):** When you edit an already-registered C function in `overrides/src/*.c`, you only need to re-run `./docker/build-aarch64.sh` and copy `sims-r36h.aarch64` — **you do not need to rebuild `sims_guest.aarch64.so`**.

### 3. Translate Game Binaries (`sims_guest.wasm` + Metadata + Block Table)

Mount your legal copy of *The Sims: Complete Collection* **read-only (`:ro`)**:

```bash
docker run --rm \
  -v "$PWD":/work -w /work/crates/native-host \
  -v "/path/to/The Sims":/gamedata:ro \
  -v sims1-cargo-cache:/cargo-cache \
  -e CARGO_HOME=/cargo-cache/cargo \
  -e RUSTUP_HOME=/cargo-cache/rustup \
  -e CARGO_TARGET_DIR=/cargo-cache/target \
  sims1-r36h-aarch64-build:latest bash -c '
    export PATH="/usr/local/cargo/bin:$PATH"
    cargo run --profile release-fast --features jit --bin compile_guest -- \
      /gamedata /work/build_cache --keep-wasm --no-aot
  '
```

*(Omit `--no-aot` if you also want `sims_guest.aarch64.cwasm` built in parallel via `OptLevel::Speed`; cap threads with `-e RAYON_NUM_THREADS=4` if needed.)*

### 4. Build Sharded `wasm2c` Shared Library (`sims_guest.aarch64.so`)

```bash
./scripts/build_wasm2c_so.sh --arch aarch64
# Optional x86_64 build for PC differential & headless tests:
./scripts/build_wasm2c_so.sh --arch x86_64
```

This splits `build_cache/sims_guest.wasm` into 256 C shards, patches only the VA hooks listed in `overrides/overrides.txt`, caches all 256 `.o` files under `build_cache/wasm2c_obj/<arch>/` (`~8s` incremental rebuilds), compiles with `clang -O2 -mcpu=cortex-a35 -fPIC -fvisibility=hidden`, and links with `ld.lld -shared` → `build_cache/sims_guest.aarch64.so` (`42 MiB`).

### 5. Run Unit & Differential Tests (Optional)

```bash
# Upstream runtime unit + integration tests
docker run --rm -v "$PWD":/work -v sims1-cargo-cache:/cargo-cache \
  -e CARGO_HOME=/cargo-cache/cargo -e RUSTUP_HOME=/cargo-cache/rustup -e CARGO_TARGET_DIR=/cargo-cache/target \
  -w /work sims1-r36h-aarch64-build:latest bash -c \
  'export PATH="/usr/local/cargo/bin:$PATH"; cargo test -p sims-runtime --profile release-fast'

# Native-host unit + Wasmtime vs wasm2c differential tests (requires x86_64 .cwasm + .so in build_cache/)
docker run --rm -v "$PWD":/work -v sims1-cargo-cache:/cargo-cache \
  -e CARGO_HOME=/cargo-cache/cargo -e RUSTUP_HOME=/cargo-cache/rustup -e CARGO_TARGET_DIR=/cargo-cache/target \
  -w /work/crates/native-host sims1-r36h-aarch64-build:latest bash -c \
  'export PATH="/usr/local/cargo/bin:$PATH"; cargo test --profile release-fast --features jit --bin sims-native-host'
```

---

## Known Issues

* **In-Game "Save & Exit" Triggers Cold Boot on Next Launch**: Using the in-game **Save & Exit** (or Quit) menu option updates `UserData` as the process tears down, invalidating `warmboot.snap` and forcing the next launch to perform a full **~235 s Cold Boot**.
  * **Workaround (Avoid Save & Exit)**: Use the in-game **Save** option (without exiting) — or press **`Select + L2`** to manually update `warmboot.snap` — and then quit the game cleanly using **`Select + Start`**.
* **Picture-in-Picture (PiP) FPS Drop (`10–12 FPS`)**: While the in-game Picture-in-Picture mini-window is active (e.g., during off-screen Sim events, phone calls, or visitors), Live Play drops from `44–50–58 FPS` to **`10–12 FPS`** because the engine renders two isometric viewports simultaneously on the RK3326 CPU.
  * **Workaround**: Frame rate recovers immediately once the PiP window closes, or you can disable **Picture-in-Picture** in the in-game **Game Options**.
* **Dense Lot Camera Panning (`14–18 FPS`)**: Panning across heavily furnished lots with multiple Sims and objects is CPU-bound at **`14–18 FPS`** on the RK3326 Cortex-A35 (even with `SIMS_PAN_LOD="auto"` and `SIMS_ISO_CULL="1"`).
  * **Workaround**: Optionally enable `SIMS_GPU_SMOOTH_PAN="1"` in `sims.cfg` (or `Sims_Config.sh`) for 60 FPS GPU-interpolated smooth panning.

---

## Roadmap

See [`PLAN.md`](PLAN.md), [`plans/archive-phase1-4.md`](plans/archive-phase1-4.md), and [`KNOWLEDGE.md`](KNOWLEDGE.md) for full engineering details.

* **Foundations (Complete)**:
  - [x] **Phase 0–1**: `sims_guest.wasm` → Wasmtime 51 ARM64 AOT + KMSDRM/GLES2 + ALSA + 60 FPS `.cur` overlay + read-only VFS (`3.4–7.0 FPS` baseline).
  - [x] **Phase 2**: Complete `GO-Super Gamepad` controls (`SmoothPan`, `OSK`, `1:1` Zoom, `Sims_Config.sh`) & **Native Thai (`CP874` + `rustybuzz` GDI `DrawTextA`)**.
  - [x] **Phase 3 (M3.1–M3.15)**: NEON blitters, `op = 1..=45` kernels, inline Wasm shims, multi-core D3D, `DynamicPanLOD`, `SNAP_VERSION = 6` LZ4 (`Select + L2`), pushing `.cwasm` to `43.5–60` Live / `8–12–16` Dense Pan.
  - [x] **Phase 4**: `playfe` packaging, `lld` + `release-fast` + parallel AOT, `.github/workflows/release.yml`.
* **Native C Recomp Era (Active)**:
  - [x] **Milestone 1**: Dual-backend sharded `wasm2c` (`.so`) + host-side C override layer (`overrides/`) + `KernelHost` (`op = 1..=45`) verified live on R36H (**Pause `57–59–60`**, **Buy `59–60`**, **Play `42–48–54`**, **Pause Pan `12–16–20`**, **Dense Pan `8–12–16`**, RSS `223.9–319.9 MiB`).
  - [x] **Milestone 2 & 2.2**: Eliminated `op=41..44` aliasing fallbacks (`0` fallbacks) and implemented **11 host-linked C + ARM64 NEON overrides** (`overrides/src/*.c`), verified live on R36H (**Pause `59–60`**, **Buy `56–60`**, **Play `44–50–58`**, **Pause Pan `16–20`**, **Buy Pan `20–22–26`**, **Play Dense Pan `14–18`**, RSS **`219.1–275.5 MiB`**).
  - [x] **Milestone 3 (E1)**: True Curved-HUD 60 FPS GPU Smooth Pan on Mali-G31 (opt-in via `SIMS_GPU_SMOOTH_PAN="1"`, `0` default).
  - [x] **Milestone 4**: playOS E2E & Release Verification (`v0.4.0` / `v0.4.1`).

---

## Compatibility, License & Credits

* **Upstream Project**: Huge thanks to **[NickStarlight/the-sims-wasm](https://github.com/NickStarlight/the-sims-wasm)** for creating the original x86-to-WASM compiler and Win32/DirectX Rust runtime that makes this handheld port possible.
* **Source Code License**: Licensed under the **[WTFPL](https://www.wtfpl.net/about/)**, matching upstream.
* **Disclaimer**: *The Sims* and all related game assets are trademarks and copyrights of Electronic Arts / Maxis. No copyrighted game binaries or assets are included in this repository. For the modern official Windows release, support EA by purchasing [The Sims: Legacy Collection on Steam](https://store.steampowered.com/app/3314060/The_Sims_Legacy_Collection/).
