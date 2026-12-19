<div align="center">
  <img src="ports/images/sims-thumb.png" alt="The Sims 1 R36H/R36S Native ARM64 Port" width="220" />
  <h1>The Sims 1: The Complete Collection — R36H / R36S Port</h1>
  <p>
    <strong>Native ARM64 port of <em>The Sims 1: The Complete Collection (v1.9.1.0)</em> for RK3326 handheld consoles (R36H / R36S running dArkOS / ArkOS / PlayOS)</strong><br />
    Built on top of <a href="https://github.com/NickStarlight/the-sims-wasm">NickStarlight/the-sims-wasm</a> (WTFPL)
  </p>
</div>

---

Play the original PC version of *The Sims 1: The Complete Collection* natively on your R36H or R36S handheld — no PC emulator or web browser required. Your legal copy of the game is converted into a lightweight native ARM64 library (`wasm2c`) that runs smoothly within the handheld's 1 GB of RAM.

## Performance at a Glance (R36H)

- **Gameplay**: Up to **59–60 FPS** paused/buy mode, **44–58 FPS** in live play, and **14–26 FPS** while panning across furnished lots.
- **Startup & Memory**: First boot takes ~4 minutes, then subsequent launches restore in **~3–4.5 seconds** using **~220–275 MB RAM**.
- **Smooth Controls**: Cursor and on-screen keyboard always run at a crisp **60 FPS**.

## Features

- **Fast Resume & Quick Save**: Saves a snapshot of your running game so future launches jump straight to the neighborhood in seconds. Press `Select + L2` anytime to update the snapshot manually.
- **Smooth Cursor & Pixel Zoom**: Crisp hardware-rendered mouse cursor at 60 FPS with optional `1:1` pixel zoom (`Select + R3`) and an optional FPS counter in the top-right corner.
- **Built-in On-Screen Keyboard (`R3`)**: Easy handheld typing for Sim and family names, movable between the top and bottom of the screen (`L1`/`R1`).
- **Auto-Dialog Navigation**: Automatically snaps the cursor to popup dialogs, Help windows, and family creation screens so you can navigate comfortably with the D-Pad and buttons.
- **Native Thai Support**: Supports Thai text (`SIMS_LANG="Thai"`) with properly positioned vowels and tone marks alongside the default English version.
- **On-Device Settings (`Sims_Config`)**: Configure language, controls, zoom, FPS cap, and more directly on your handheld without editing text files.
- **Safe Read-Only Game Files**: Your original game folder is never modified. All saves, settings, and snapshots stay isolated inside `saves/`, and widescreen 1080p patch files are ignored automatically.

---

## Installation & Setup (R36H / R36S)

### Requirements
You must own a DRM-free copy of **The Sims 1: The Complete Collection (v1.9.1.0)** — *The Sims: Legacy Collection* (Steam) and SafeDisc-encrypted executables are not supported. This repository does **not** distribute `Sims.exe`, game DLLs, asset archives, or compiled binaries derived from copyrighted game files.

### Steps

1. Download `sims-r36h-v*.zip` and the portable `wasm2c` builder for your PC (`sims-wasm2c-builder-win-x86_64.zip` for Windows or `sims-wasm2c-builder-linux-x86_64.tar.gz` for Linux) from **[Releases](https://github.com/assajree/the-sims-wasm-r36/releases)**.
2. Extract `sims-r36h-v*.zip` into `/roms/ports/` on your SD card.
3. Extract `sims-wasm2c-builder-*` on your PC (keep the `toolchain/` folder next to `sims-builder`), then convert your legal copy of *The Sims: Complete Collection*:
   - **Windows**: **Drag & drop** your `The Sims` folder onto `sims-builder-win-x86_64.exe` (it outputs `sims_guest.aarch64.so`, `sims_guest.meta.json`, and `sims_guest.blocks.bin` into `sims_r36h_out/`).
   - **Linux**: `./sims-builder-linux-x86_64 "/path/to/The Sims" ./out`
4. Copy the 3 generated files (`sims_guest.aarch64.so`, `sims_guest.meta.json`, `sims_guest.blocks.bin`) into `/roms/ports/sims/`.
5. Copy your original game files into `/roms/ports/sims/gamedata/`.
6. Launch **sims** from the **Ports** menu on your handheld.

### SD Card Layout (`/roms/ports/`)

```text
/roms/ports/
├── sims.sh                             # Main launcher
├── Sims_Config.sh                      # On-device settings & button remapper
├── images/
│   ├── sims-thumb.png                  # Cover art for sims
│   └── Sims_Config-thumb.png           # Cover art for Sims_Config
└── sims/
    ├── sims-r36h.aarch64               # Native game host
    ├── sims_guest.aarch64.so           # Converted game library (from builder)
    ├── sims_guest.meta.json            # Game metadata (from builder)
    ├── sims_guest.blocks.bin           # Fast-resume table (from builder)
    ├── sims.cfg                        # User settings
    ├── controls.cfg                    # Optional custom button layout
    ├── fonts/                          # Optional Thai fonts
    ├── saves/                          # Auto-created saves & fast-resume snapshot
    └── gamedata/                       # Your copy of The Sims: Complete Collection (read-only)
```

---

## Configuration (`Sims_Config` & `sims.cfg`)

The easiest way to change settings is via **Sims_Config** in the **Ports** menu. You can also edit `/roms/ports/sims/sims.cfg` directly.

| Variable | Default | Description |
| :--- | :--- | :--- |
| `SIMS_LANG` | `Thai` | Game language (`Thai` or `USEnglish`) |
| `SIMS_FPS_CAP` | `20` | Target FPS cap (`10`, `15`, `20`, `30`, or `60`; disabled during loading) |
| `SIMS_SHOW_FPS` | `0` | Show FPS counter in the top-right corner (`0` = off, `1` = on) |
| `SIMS_CURSOR_SPEED` | `480` | Left Stick cursor speed (pixels/sec) |
| `SIMS_SWAP_AB` | `auto` | OK / Cancel button layout (`auto` follows your OS, `a`, or `b`) |
| `SIMS_SPLASH_SECONDS` | `10` | Loading screen duration on resume (`0` = skip instantly, or press `Start`) |
| `SIMS_AUDIO_RATE` | `44100` | Audio sample rate (Hz) |
| `SIMS_AUTO_DIALOG_MOUSE` | `1` | Auto-snap cursor to popup dialogs & creation screens (`1` = on, `0` = off) |

<details>
<summary><strong>Advanced settings</strong></summary>

| Variable | Default | Description |
| :--- | :--- | :--- |
| `SIMS_FILTER` | `linear` | Scaling filter for `800×600 → 640×480` (`linear` or `nearest`) |
| `SIMS_CURSOR_SCALE` | `1.0` | Cursor size multiplier |
| `SIMS_CURSOR_SPEED_NORMAL` / `FAST` | `480` / `640` | 2-tier cursor speed presets (px/sec) |
| `SIMS_SLOW_MOUSE_SPEED` | `224` | Precision slow-mouse speed (px/sec) |
| `SIMS_SPLASH_SLIDE_MS` / `HOLD_MS` | `1800` / `1500` | Splash marquee slide & hold durations (ms) |
| `SIMS_FONT_BOOST` | `0` | Extra Thai font size boost (`0`, `1`, `2`, ...) |
| `SIMS_FPS_CAP_MODE` | `guest` | `guest` keeps cursor/OSK at 60 FPS; `both` caps everything to save battery |
| `SIMS_COLD_BOOT_MODE` | `smooth` | First-boot loading mode (`smooth` or `fast`) |
| `SIMS_PAN_MODE` | `smooth` | Right Stick pan style (`smooth` analog or `classic` arrow keys) |
| `SIMS_PAN_SPEED` | `320` | Max analog pan speed (`120..800`) |
| `SIMS_PAN_INVERT` | `1` | Invert Right Stick camera panning (`1` = inverted, `0` = normal) |
| `SIMS_PAN_LOD` | `auto` | Lower detail briefly during heavy lot panning (`auto` or `off`) |
| `SIMS_ISO_CULL` | `1` | Skip off-screen/empty tiles for faster rendering (`1` = on, `0` = off) |
| `SIMS_DIALOG_MOUSE_RESTORE` | `0` | Restore previous cursor position after closing a dialog (`1` = on, `0` = off) |
| `SIMS_GFX_SHADOWS` / `LIGHTING` / `TRANS_UI` | `0` | In-game graphic toggles (`0` = off, `1` = on) |
| `SIMS_GFX_TERRAIN` / `CHAR` | `med` / `low` | Terrain and character detail presets |
| `SIMS_GFX_PIP` | `0` | Live Picture-in-Picture window (`0` = off by default, `1` = on) |
| `SIMS_EXIT_SNAP_FORCE` | `pick_family,create_family,create_sim` | Screens that always save `warmboot.snap` on exit |
| `SIMS_EXIT_SNAP_OTHER` | `off` | Auto-save `warmboot.snap` on exit for all other screens (`on` / `off`) |

</details>

---

## Controls (`GO-Super Gamepad` — Default Preset)

*(All buttons can be remapped anytime using **Sims_Config** → `controls.cfg`.)*

| Input | Action |
| :--- | :--- |
| **Left Analog Stick** | Move mouse cursor |
| **Right Analog Stick** | Pan camera |
| **D-Pad Up / Down** | Zoom In / Out |
| **D-Pad Left / Right** | Rotate Camera *(or switch buttons on popup dialogs)* |
| **OK (`A` or `B`, OS auto)** | Left Click (hold to drag) |
| **Back (opposite of OK)** | Right Click / Cancel |
| **X** (`b2`) | Toggle Build Mode |
| **Y** (`b3`) | Toggle Buy Mode |
| **L1 / R1** (`b4` / `b5`) | Game Speed Down / Up |
| **L2 / R2** (`b6` / `b7`) | Wall Mode Up / Down |
| **L3** (`b14`) | Floor Up / Down |
| **R3** (`b15`) | Toggle **On-Screen Keyboard** |
| **Select** (`b12`) | `Space` (Switch Sim / Rotate object) |
| **Start** (`b13`) | Play / Pause & Skip loading screen |
| **Select + L2** | Save fast-resume snapshot (`warmboot.snap`) |
| **Select + R3** | Toggle **1:1 Pixel Zoom** centered on cursor |
| **Select + Start** | Quit game cleanly |

> **While On-Screen Keyboard (`R3`) is open:**
> - **D-Pad / Left Stick**: Move selection
> - **OK (`B` or `A`, OS auto)**: Type key
> - **Y**: Backspace · **X**: Toggle `Shift`
> - **L1 / R1**: Move keyboard (**Bottom ↔ Top**)
> - **Start**: Press `Enter` and close · **Back / R3**: Close keyboard

---

## Known Issues

- **In-game "Save & Exit" forces a slow next boot**: Exiting through the game's menu changes save files on shutdown, which invalidates the fast-resume snapshot and causes a ~4 minute cold boot next time.
  - **Workaround**: Use the in-game **Save** option (without exiting) — or press **`Select + L2`** — then quit with **`Select + Start`**.
- **Picture-in-Picture (PiP) slows gameplay (disabled by default)**: Because rendering two views at once drops Live Play to **10–12 FPS**, Live PiP is turned **off by default** (`SIMS_GFX_PIP="0"`). You can re-enable it anytime via **Sims_Config** or in-game **Game Options** if preferred.
- **Dense lot panning (`14–18 FPS`)**: Panning across heavily furnished lots with many Sims is demanding on the RK3326 CPU.

---

<details>
<summary><strong>For Developers: Architecture, Repository Layout & Building from Source</strong></summary>

### Architecture

```text
Offline Build (x86_64 Linux Host + Docker `sims1-r36h-aarch64-build:latest`)
  Sims.exe + gimex.dll + ijl10.dll (v1.9.1.0)
                    │
                    ▼  crates/compiler (compile_guest --keep-wasm --no-aot)
             sims_guest.wasm  (42.2 MiB, WASM 1.0 MVP) + .meta.json + .blocks.bin
                    │
                    ▼  Sharded wasm2c (clang -O2 + lld)
             sims_guest.aarch64.so (42 MiB, 256 shards)

Runtime on R36H (ARM64 — 1 GB RAM)
  sims-r36h.aarch64 (hosts overrides/src/*.c, no Cranelift)
     ├── dlopen(sims_guest.aarch64.so)
     ├── SharedGuestMemory (4 GiB + 64 MiB mmap, guard pages, cooperative threads)
     ├── KernelHost (`op = 1..=47`) + Host-Linked C/NEON Overrides (`overrides/`)
     ├── sims_runtime (Win32 / DirectDraw / D3D3 / DirectSound / CP874 + rustybuzz)
     ├── Read-only mmap VFS + Multi-Core LZ4 Snapshot v6
     └── SDL2 KMSDRM + Mali-G31 GLES2 (RGB565 + 60 FPS .cur / OSK) + ALSA + Gamepad
```

### Repository Layout

| Path | Description |
| :--- | :--- |
| `crates/compiler` | Upstream Rust x86 PE → WebAssembly static translator |
| `crates/runtime` | Upstream Rust Win32/DDraw/D3D3/Audio runtime + snapshot serialization |
| `crates/native-host` | Standalone R36H native Linux/ARM64 host crate (isolated `[workspace]`) |
| `overrides/` | Host-side editable C/NEON override layer (`overrides.txt`, `src/*.c`) & `wasm2c` glue |
| `scripts/` | Sharded `wasm2c` builder (`build_wasm2c_so.sh`, `patch_wasm2c_overrides.py`) |
| `ports/` | R36H launcher scripts (`sims.sh`, `Sims_Config.sh`), default `sims.cfg`, and cover art |
| `docker/` | ARM64 cross-compile Docker image & build scripts |
| `PLAN.md` / `plans/` / `KNOWLEDGE.md` | Active roadmap, archived logs, and reverse-engineering notes |

### Building from Source (Docker)

All cross-compilation runs inside `sims1-r36h-aarch64-build:latest` (`rust:1.88-slim`, `gcc-aarch64-linux-gnu`, `clang`, `lld`, `python3`, and WABT `1.0.42`).

#### 1. Build the Cross-Compile Docker Image

```bash
docker build -f docker/Dockerfile.aarch64 -t sims1-r36h-aarch64-build:latest docker
```

#### 2. Cross-Compile Native ARM64 Host (`sims-r36h.aarch64`)

```bash
./docker/build-aarch64.sh        # Release build (lto=thin) — required for benchmarks & releases
./docker/build-aarch64.sh --fast # Optional release-fast (lto=false) for quick dev iteration
```

> **Tip:** When editing an already-registered C function in `overrides/src/*.c`, you only need to re-run `./docker/build-aarch64.sh` and copy `sims-r36h.aarch64` — no need to rebuild `sims_guest.aarch64.so`.

#### 3. Translate Game Binaries (`sims_guest.wasm` + Metadata + Block Table)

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

#### 4. Build Sharded `wasm2c` Shared Library (`sims_guest.aarch64.so`)

```bash
./scripts/build_wasm2c_so.sh --arch aarch64
# Optional x86_64 build for PC tests:
./scripts/build_wasm2c_so.sh --arch x86_64
```

#### 5. Run Unit Tests (Optional)

```bash
# Upstream runtime tests
docker run --rm -v "$PWD":/work -v sims1-cargo-cache:/cargo-cache \
  -e CARGO_HOME=/cargo-cache/cargo -e RUSTUP_HOME=/cargo-cache/rustup -e CARGO_TARGET_DIR=/cargo-cache/target \
  -w /work sims1-r36h-aarch64-build:latest bash -c \
  'export PATH="/usr/local/cargo/bin:$PATH"; cargo test -p sims-runtime --profile release-fast'

# Native-host unit tests
./docker/test-native-host.sh
```

</details>

---

## Compatibility, License & Credits

- **Upstream Project**: Huge thanks to **[NickStarlight/the-sims-wasm](https://github.com/NickStarlight/the-sims-wasm)** for creating the original x86-to-WASM compiler and Win32/DirectX Rust runtime that makes this handheld port possible.
- **Source Code License**: Licensed under the **[WTFPL](https://www.wtfpl.net/about/)**, matching upstream.
- **Disclaimer**: *The Sims* and all related game assets are trademarks and copyrights of Electronic Arts / Maxis. No copyrighted game binaries or assets are included in this repository. For the modern official Windows release, support EA by purchasing [The Sims: Legacy Collection on Steam](https://store.steampowered.com/app/3314060/The_Sims_Legacy_Collection/).
